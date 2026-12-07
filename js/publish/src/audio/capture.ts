import * as Browser from "@moq/browser";
import { Duration, now, wall } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import { type Computed, Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import { hosted } from "../assets.ts";
import { Fanout } from "../fanout.ts";
import * as MediaClock from "../media-clock.ts";
import { follow } from "../media-timeline.ts";
// A blob: URL, or a hosted file when assets() is set; see vite-plugin-worklet.
import CaptureWorklet from "./capture-worklet.ts?worklet";
import { Stamper } from "./drift.ts";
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

/** The PCM format frames actually arrive in, which is not always the one we asked for. */
export interface Format {
	/** The rate the frames were captured or decoded at, in Hz. */
	sampleRate: number;

	/** The channel count the frames carry. */
	channelCount: number;
}

// How many capture quanta a rendition may fall behind before it starts losing the oldest. A worklet
// pushes on the audio thread and can't be told to wait. Roughly 85ms at 48kHz.
const QUEUE = 32;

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
	// The track or decoded samples to pump PCM off.
	source: Getter<Source | undefined>;

	// Whether to hold the capture device. Defaults to true. Decoded samples ignore this: there's no device to release,
	// and their stream is one-shot, so dropping it would mean never reading it again.
	enabled: Getter<boolean>;
};

/** Constructor options: the wired inputs plus the live-editable format knobs. */
export type CaptureProps = Inputs<CaptureInput> & {
	// Seed a value or wire a Signal; also live-editable via the matching field.
	sampleRate?: number | Signal<number | undefined>;
	channelCount?: number | Signal<number | undefined>;
};

/** Signals the capture derives. */
export type CaptureOutput = {
	// The PCM to encode, replaced whenever the source changes. Subscribe for a stream of your own:
	// several renditions share one capture, and each needs every frame rather than the newest.
	frames: Getter<Fanout<AudioFrame> | undefined>;

	// The format the frames arrive in, or undefined while there's no capture.
	format: Getter<Format | undefined>;

	// The head of the Web Audio graph, when there is one, so callers can tap the raw capture.
	// On Windows and desktop Linux, its context renders to no device where the browser supports
	// `sinkId`, so nothing connected to its destination is heard there. Undefined for decoded samples, which never touch Web Audio.
	root: Getter<AudioNode | undefined>;
};

/**
 * Pumps PCM off an audio {@link Source} onto a stream the encoder reads.
 *
 * Absorbs the difference between the two kinds of source. A capture track is sampled through a Web
 * Audio graph and an AudioWorklet; decoded samples already carry their container's timestamps, so
 * they only need converting to planar buffers. Routing those through a realtime graph would
 * resample and restamp them, which is the whole thing publishing a file has to avoid.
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

	// How many graph-building runs threw for their current inputs, so no format is coming until one
	// reruns.
	readonly #failures = new Signal(0);

	/**
	 * @internal Whether a track's format can't arrive until something outside the capture changes: the
	 * page's first click or keypress, or new inputs after its graph failed to build.
	 */
	readonly blocked: Computed<boolean>;

	#signals = new Effect();

	constructor(props?: CaptureProps) {
		this.in = {
			source: getter(props?.source),
			enabled: getter(props?.enabled ?? true),
		};
		this.sampleRate = Signal.from<number | undefined>(props?.sampleRate);
		this.channelCount = Signal.from<number | undefined>(props?.channelCount);
		this.blocked = this.#signals.computed((effect) => effect.get(this.#failures) > 0 || effect.get(this.#waiting));

		this.#signals.run(this.#guard(this.#run.bind(this)));
	}

	// Count a throw from `fn` as a failure until its effect reruns, so a graph that can't build
	// reports blocked instead of leaving the encoder waiting on a format forever.
	#guard(fn: (effect: Effect) => void): (effect: Effect) => void {
		return (effect) => {
			try {
				fn(effect);
			} catch (err) {
				this.#fail(effect);
				throw err;
			}
		};
	}

	#fail(effect: Effect): void {
		this.#failures.update((n) => n + 1);
		effect.cleanup(() => this.#failures.update((n) => n - 1));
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

		const fanout = new Fanout(source.samples.pipeThrough(planar()), { queue: QUEUE });
		effect.cleanup(() => fanout.close());

		effect.set(this.#out.format, { sampleRate, channelCount }, undefined);
		effect.set(this.#out.frames, fanout, undefined);
	}

	#runTrack(source: SourceConfig, effect: Effect): void {
		// Releasing the capture device while disabled is the whole point of gating on `enabled`.
		if (!effect.get(this.in.enabled)) return;

		const settings = source.track.getSettings();
		const sampleRate = effect.get(this.sampleRate) ?? pickCaptureRate(settings.sampleRate);

		// macOS misreports a mono mic as stereo: getSettings().channelCount is undefined and
		// MediaStreamAudioSourceNode.channelCount defaults to 2, so the graph carries (and Opus
		// encodes) duplicated mono as stereo. Prefer an explicitly requested channel count, from
		// the prop or the track's applied getUserMedia constraint, and force the worklet to mix to it.
		const requestedChannels = effect.get(this.channelCount) ?? requestedChannelCount(source.track);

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

		// A context starts suspended even after a gesture, until it resumes a moment later; only one
		// still waiting on the page's first gesture may wait indefinitely.
		effect.run((inner) => {
			const waiting = !inner.get(running) && !navigator.userActivation?.hasBeenActive;
			inner.set(this.#waiting, waiting, false);
		});

		const root = new MediaStreamAudioSourceNode(context, {
			mediaStream: new MediaStream([source.track]),
		});
		effect.cleanup(() => root.disconnect());

		const loaded = new Signal(false);

		// Async because we need to wait for the worklet to be registered.
		effect.spawn(async () => {
			// Race the module load against teardown. If teardown wins, bail before flagging it loaded: the
			// module registration was abandoned, so building against its name would throw. Gate on the race
			// result, not `context.state`, because `AudioContext.close()` only flips `.state` to "closed"
			// synchronously on Chrome (Firefox/Safari report "suspended").
			try {
				const ok = await effect.race([
					CaptureWorklet(hosted.url).then(async (url) => {
						await context.audioWorklet.addModule(url);
						return true;
					}),
				]);
				if (ok) loaded.set(true);
			} catch (err) {
				this.#fail(effect);
				throw err;
			}
		});

		// Only capture while the graph runs. A suspended graph carries nothing, so it has no format: the
		// encoder announces no audio until samples actually flow, and drops it again if Safari
		// interrupts the context.
		effect.run(
			this.#guard((inner) => {
				if (!inner.get(loaded) || !inner.get(running)) return;

				const channelCount = requestedChannels ?? settings.channelCount ?? root.channelCount;
				const worklet = new AudioWorkletNode(context, "capture", {
					numberOfInputs: 1,
					numberOfOutputs: 0,
					channelCount,
					// "explicit" forces Web Audio to (down)mix the input to channelCount before the
					// worklet sees it. The default "max" just follows the input, which is the unreliable
					// path on macOS. Only force it when we actually have a requested count to honor.
					channelCountMode: requestedChannels !== undefined ? "explicit" : "max",
				});
				// The edge originates at root, so only root can remove it; the worklet has no outputs.
				root.connect(worklet);
				inner.cleanup(() => root.disconnect(worklet));

				const fanout = new Fanout(this.#drain(worklet, context.sampleRate, inner), { queue: QUEUE });
				inner.cleanup(() => fanout.close());
				inner.cleanup(() => this.#out.format.set(undefined));

				inner.set(this.#out.root, root);
				inner.set(this.#out.frames, fanout);
			}),
		);
	}

	// Turn the quanta the worklet pushes into a stream. The audio thread can't be asked to wait, so
	// this never applies backpressure; the fanout above bounds each reader instead. A drop shows up
	// downstream as a timestamp gap, which the framer re-anchors on rather than silently sliding.
	//
	// Audio is stamped on the same media clock as video (see video/processor.ts), so both tracks share
	// an epoch and stay in sync: by sample count, steered onto when the audio thread rendered each
	// quantum. Its own wall time, rather than when it reached this thread, so a stalled page delays
	// the audio without making it look captured late.
	#drain(worklet: AudioWorkletNode, sampleRate: number, effect: Effect): ReadableStream<AudioFrame> {
		return new ReadableStream<AudioFrame>(
			{
				start: (controller) => {
					// The sample count stops while the host sleeps, so the timeline also takes the media
					// clock's suspend jumps, or audio would land behind video by the sleep.
					const jumps = follow();
					// The jumps the timeline has taken, and when the last quantum was rendered.
					let jumped = 0;
					let rendered: number | undefined;
					const stamper = new Stamper(sampleRate);
					effect.event(worklet.port, "message", (event: Event) => {
						const arrived = MediaClock.capture(now()).asMicros();
						const at = wall().asUnixMillis();
						const posted = (event as MessageEvent<WorkletFrame>).data;
						const channelCount = posted.channels.length;
						if (!channelCount) return;

						// The channel count is unreliable on some platforms (Apple's Safari), so
						// record what actually arrives rather than what we asked for.
						if (this.#out.format.peek()?.channelCount !== channelCount) {
							this.#out.format.set({ sampleRate, channelCount });
						}

						// The quantum's first sample was captured at least its own length before it was rendered.
						const delay = Math.max(at - posted.rendered, 0) * 1_000;
						const captured = arrived - delay - (posted.channels[0].length / sampleRate) * 1_000_000;
						// The audio thread's wall time skips the suspend too, so the jump lands on the first
						// quantum rendered after it, however late that reaches this thread: one in flight across
						// it was captured before.
						if (rendered !== undefined && posted.rendered - rendered > SKIP) jumped = jumps();
						rendered = posted.rendered;
						const frame = stamper.push(posted.channels, captured, jumped);
						if (frame && (controller.desiredSize ?? 0) > 0) controller.enqueue(frame);
					});
					worklet.port.start();
				},
			},
			{ highWaterMark: QUEUE },
		);
	}

	/** Stop capturing and release the graph. */
	close(): void {
		this.#signals.close();
	}
}

// Split each AudioData into one planar float buffer per channel, converting the sample format when
// the decoder hands us something else.
function planar(): TransformStream<AudioData, AudioFrame> {
	return new TransformStream<AudioData, AudioFrame>({
		transform(data, controller) {
			const channels: Float32Array[] = [];

			for (let index = 0; index < data.numberOfChannels; index++) {
				const plane = new Float32Array(data.numberOfFrames);
				data.copyTo(plane, { planeIndex: index, format: "f32-planar" });
				channels.push(plane);
			}

			controller.enqueue({ timestamp: Duration.micros(data.timestamp), channels });
			data.close();
		},
	});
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
