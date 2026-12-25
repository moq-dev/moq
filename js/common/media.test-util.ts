import { Duration, sleep, wall } from "@moq/clock";
import { stubGlobals } from "./globals.test-util.ts";

export { stubGlobals } from "./globals.test-util.ts";

type CaptureMode = "pending" | "gated";

/** Install the WebAudio surface used by capture tests and restore it on disposal. */
export function stubAudioCapture(
	mode: CaptureMode = "gated",
	addModule: () => Promise<void> = () => Promise.resolve(),
	userAgent = "",
): {
	contexts: {
		state: string;
		sampleRate: number;
		transition(state: string): void;
	}[];
	worklets: {
		port: EventTarget & { start(): void };
		render(rendered?: number, samples?: number, value?: number): void;
	}[];
	roots: { outputs: Set<unknown> }[];
	requested: (AudioContextOptions & { sinkId?: unknown })[];
	audioWorkletNodes: number;
	gesture(): void;
	[Symbol.dispose](): void;
} {
	const page = new EventTarget();
	let activated = mode === "pending";
	let audioWorkletNodes = 0;
	const contexts: {
		state: string;
		sampleRate: number;
		transition(state: string): void;
	}[] = [];
	const worklets: {
		port: EventTarget & { start(): void };
		render(rendered?: number, samples?: number, value?: number): void;
	}[] = [];
	const roots: { outputs: Set<unknown> }[] = [];
	const requested: (AudioContextOptions & { sinkId?: unknown })[] = [];
	const pendingModule = () => new Promise<void>(() => {});

	class Context extends EventTarget {
		state = mode === "pending" ? "running" : "suspended";
		sampleRate: number;
		audioWorklet = { addModule: mode === "pending" ? pendingModule : addModule };
		constructor(options?: AudioContextOptions) {
			super();
			this.sampleRate = options?.sampleRate ?? 48_000;
			requested.push(options ?? {});
			contexts.push(this);
		}
		resume(): Promise<void> {
			if (mode === "gated" && (!activated || this.state === "interrupted")) return new Promise(() => {});
			this.transition("running");
			return Promise.resolve();
		}
		close(): Promise<void> {
			return Promise.resolve();
		}
		transition(state: string): void {
			if (this.state === state) return;
			this.state = state;
			this.dispatchEvent(new Event("statechange"));
		}
	}

	class GraphNode {
		channelCount = 2;
		outputs = new Set<unknown>();
		constructor() {
			roots.push(this);
		}
		connect(node: unknown): void {
			this.outputs.add(node);
		}
		disconnect(node?: unknown): void {
			if (node === undefined) this.outputs.clear();
			else if (!this.outputs.delete(node)) throw new DOMException("not connected", "InvalidAccessError");
		}
	}

	class Worklet {
		port = Object.assign(new EventTarget(), { start() {} });
		constructor() {
			if (mode === "pending") {
				audioWorkletNodes++;
				throw new DOMException("Unknown AudioWorklet name 'capture'", "InvalidStateError");
			}
			worklets.push(this);
		}
		connect(): void {}
		disconnect(): void {}
		render(rendered = wall().asUnixMillis(), samples = 128, value = 0): void {
			this.port.dispatchEvent(
				new MessageEvent("message", { data: { channels: [new Float32Array(samples).fill(value)], rendered } }),
			);
		}
	}

	class MediaStream {}
	const globals = {
		document: page,
		navigator: {
			userAgent,
			userActivation: {
				get hasBeenActive() {
					return activated;
				},
			},
		},
		AudioContext: Context,
		MediaStream,
		MediaStreamAudioSourceNode: GraphNode,
		GainNode: GraphNode,
		AudioWorkletNode: Worklet,
	};
	const handle = stubGlobals(globals);
	return {
		contexts,
		worklets,
		roots,
		requested,
		get audioWorkletNodes() {
			return audioWorkletNodes;
		},
		gesture() {
			activated = true;
			page.dispatchEvent(new Event("pointerdown"));
		},
		[Symbol.dispose]() {
			handle[Symbol.dispose]();
		},
	};
}

/** A small AudioData stand-in that carries planar PCM for codec pipeline tests. */
export class FakeAudioData implements AudioData {
	readonly format: AudioSampleFormat | null;
	readonly sampleRate: number;
	readonly numberOfChannels: number;
	readonly numberOfFrames: number;
	readonly timestamp: number;
	readonly samples: Float32Array<ArrayBuffer>;

	constructor(init: AudioDataInit) {
		this.format = init.format;
		this.sampleRate = init.sampleRate;
		this.numberOfChannels = init.numberOfChannels;
		this.numberOfFrames = init.numberOfFrames;
		this.timestamp = Math.trunc(init.timestamp);
		this.samples =
			init.data instanceof Float32Array
				? init.data.slice(0, init.numberOfFrames)
				: new Float32Array(init.numberOfFrames);
	}

	get duration(): number {
		return (this.numberOfFrames / this.sampleRate) * 1_000_000;
	}

	allocationSize(): number {
		return this.samples.byteLength;
	}

	copyTo(destination: AllowSharedBufferSource): void {
		if (!(destination instanceof Float32Array))
			throw new TypeError("FakeAudioData copies only into a Float32Array");
		destination.set(this.samples);
	}

	clone(): FakeAudioData {
		return new FakeAudioData({
			format: this.format ?? "f32-planar",
			sampleRate: this.sampleRate,
			numberOfChannels: this.numberOfChannels,
			numberOfFrames: this.numberOfFrames,
			timestamp: this.timestamp,
			data: this.samples,
		});
	}

	close(): void {}
}

/** An EncodedAudioChunk stand-in whose payload remains available to a fake decoder. */
export class FakeEncodedAudioChunk implements EncodedAudioChunk {
	readonly type: EncodedAudioChunkType = "key";
	readonly timestamp: number;
	readonly duration: number | null;
	readonly byteLength = 1;
	readonly samples: Float32Array;

	constructor(init: { timestamp: number; duration?: number; samples: Float32Array }) {
		this.timestamp = init.timestamp;
		this.duration = init.duration ?? null;
		this.samples = init.samples;
	}

	copyTo(destination: AllowSharedBufferSource): void {
		const bytes = ArrayBuffer.isView(destination)
			? new Uint8Array(destination.buffer, destination.byteOffset, destination.byteLength)
			: new Uint8Array(destination);
		bytes.set([1]);
	}
}

/** Read the PCM carried by one of the shared audio stand-ins. */
export function samplesOf(chunk: unknown): Float32Array {
	if (chunk instanceof FakeEncodedAudioChunk) return chunk.samples;
	if (chunk instanceof FakeAudioData) return chunk.samples;
	throw new TypeError("expected a chunk from the shared fake codec");
}

type Answer<Config> = (config: Config) => boolean | Promise<boolean>;

/** Install scoped WebCodecs support probes and restore every prior global on disposal. */
export function stubSupport(answers: {
	video?: Answer<VideoDecoderConfig>;
	audio?: Answer<AudioDecoderConfig>;
}): Disposable {
	const values: Record<string, unknown> = {};
	const video = answers.video;
	if (video) {
		values.VideoDecoder = {
			isConfigSupported: async (config: VideoDecoderConfig) => ({ supported: await video(config), config }),
		};
	}
	const audio = answers.audio;
	if (audio) {
		values.AudioDecoder = {
			isConfigSupported: async (config: AudioDecoderConfig) => ({ supported: await audio(config), config }),
		};
		if (!globalThis.AudioEncoder) values.AudioEncoder = {};
	}
	return stubGlobals(values);
}

export class FakeAudioEncoder {
	static instances: FakeAudioEncoder[] = [];
	static probes: AudioEncoderConfig[] = [];
	static probing?: PromiseWithResolvers<void>;
	static description: ((config: AudioEncoderConfig) => Uint8Array) | undefined;
	static LAG = 0;
	static DELAY = 0;

	// Called on configure; the encoder publishes its pipeline synchronously right after.
	static onConfigure: ((config: AudioEncoderConfig) => void) | undefined;

	state: CodecState = "unconfigured";
	#output: EncodedAudioChunkOutputCallback;
	#held: { timestamp: number; duration: number; samples: Float32Array }[] = [];
	// The first channel's input not yet emitted, behind the priming.
	#pcm: number[] = [];
	#base: number | undefined;
	#encoded = 0;
	#probe = false;
	// Flushed since it was configured, after which libav's Opus encoder takes no more input.
	#ended = false;
	// Configured this tick: the probe flushes at once, while the live pipeline flushes only before a break.
	#fresh = false;
	#config?: AudioEncoderConfig;
	#error: AudioEncoderInit["error"];

	constructor(init: AudioEncoderInit) {
		this.#output = init.output;
		this.#error = init.error;
		FakeAudioEncoder.instances.push(this);
	}

	get outstanding(): number {
		return this.#held.length;
	}

	release(count: number): void {
		for (const chunk of this.#held.splice(0, count)) this.#emit(chunk);
	}

	fail(error: Error): void {
		this.state = "closed";
		this.#error(error as DOMException);
	}

	configure(config: AudioEncoderConfig): void {
		this.state = "configured";
		this.#ended = false;
		this.#config = config;
		this.#pcm = new Array(FakeAudioEncoder.DELAY).fill(0);
		this.#fresh = true;
		queueMicrotask(() => {
			this.#fresh = false;
			if (!this.#probe) FakeAudioEncoder.onConfigure?.(config);
		});
	}

	encode(data: AudioData): void {
		if (this.#ended) {
			this.fail(new Error("input after a flush"));
			return;
		}
		const duration = Math.round((data.numberOfFrames / data.sampleRate) * 1_000_000);
		this.#base ??= data.timestamp;
		const input = samplesOf(data);
		for (let i = 0; i < data.numberOfFrames; i++) this.#pcm.push(input[i] ?? 0);
		const samples = Float32Array.from(this.#pcm.splice(0, data.numberOfFrames));
		this.#held.push({ timestamp: this.#base + this.#encoded, duration, samples });
		this.#encoded += duration;
		while (this.#held.length > FakeAudioEncoder.LAG) {
			this.#emit(this.#held.shift() as { timestamp: number; duration: number; samples: Float32Array });
		}
	}

	#emit({ timestamp, duration, samples }: { timestamp: number; duration: number; samples: Float32Array }): void {
		const chunk = new FakeEncodedAudioChunk({ timestamp, duration, samples });
		const config = this.#config;
		const description = config && FakeAudioEncoder.description?.(config);
		const metadata =
			config && description
				? {
						decoderConfig: {
							codec: config.codec,
							sampleRate: config.sampleRate,
							numberOfChannels: config.numberOfChannels,
							description,
						},
					}
				: undefined;
		this.#output(chunk, metadata);
	}

	async flush(): Promise<void> {
		if (this.#fresh) {
			this.#probe = true;
			if (this.#config) FakeAudioEncoder.probes.push(structuredClone(this.#config));
			const index = FakeAudioEncoder.instances.indexOf(this);
			if (index !== -1) FakeAudioEncoder.instances.splice(index, 1);
			if (FakeAudioEncoder.probing) await FakeAudioEncoder.probing.promise;
		}
		this.release(this.outstanding);
		this.#ended = true;
		// AAC flush can also deliver the buffered lookahead, past the last submitted chunk.
		if (!this.#probe && this.#config?.codec === "mp4a.40.2" && this.#pcm.length) {
			this.#emit({ timestamp: this.#encoded, duration: 0, samples: Float32Array.from(this.#pcm) });
		}
	}

	reset(): void {
		this.state = "unconfigured";
		this.#held = [];
		this.#base = undefined;
		this.#encoded = 0;
	}

	close(): void {
		this.state = "closed";
	}
}

// Plays back the samples FakeAudioEncoder carries, priming included, trimming nothing.
export class FakeAudioDecoder {
	state: CodecState = "unconfigured";
	#output: AudioDataOutputCallback;
	#rate = 0;

	constructor(init: AudioDecoderInit) {
		this.#output = init.output;
	}

	configure(config: AudioDecoderConfig): void {
		this.state = "configured";
		this.#rate = config.sampleRate;
	}

	decode(chunk: EncodedAudioChunk): void {
		const samples = samplesOf(chunk);
		const data = new FakeAudioData({
			format: "f32-planar",
			sampleRate: this.#rate,
			numberOfChannels: 1,
			numberOfFrames: samples.length,
			timestamp: chunk.timestamp,
			data: Float32Array.from(samples),
		});
		this.#output(data);
	}

	async flush(): Promise<void> {}

	close(): void {
		this.state = "closed";
	}
}

export class FakeVideoEncoder {
	static instances: FakeVideoEncoder[] = [];
	// How many times the hardware has been probed, so a test can assert it isn't re-probed.
	static probes = 0;

	// Every accepted probe, so a test can assert a published config was actually validated.
	static accepted: { codec: string; width: number; height: number }[] = [];

	// The codec string the encoder reports in its output for a configured one. Echoes by default,
	// like Chrome and Firefox.
	static report: (codec: string) => string | undefined = (codec) => codec;

	// Whether the encoder emits a configured codec's chunks out of presentation order, as Firefox's
	// software H.264 does for High and Main.
	static reorders: (codec: string) => boolean = () => false;

	// The first NAL unit's size when the encoder ignores a configured codec's requested Annex B
	// format and emits length-prefixed NAL units with a description instead, as Safari 26's HEVC
	// encoder does. Undefined for Annex B.
	static lengthPrefixed: (codec: string) => number | undefined = () => undefined;

	// How the encoder treats a per-frame quantizer: refuses quantizer mode, as Chrome's software
	// H.264 does; accepts the mode and ignores the value, as Firefox does; or honors it.
	static quantizer: "refused" | "ignored" | "honored" = "refused";

	// Whether a new bitrate costs a keyframe, as in Firefox but not Chrome.
	static rekeys = true;

	// The coded size the encoder reports for a configured one, smaller when it crops. Unreported by default.
	static coded: (config: VideoEncoderConfig) => { codedWidth: number; codedHeight: number } | undefined = () =>
		undefined;

	// How many bytes the live encoder outputs per frame, as soon as it takes one. Undefined outputs none.
	static size: number | undefined;

	// How many probe pictures a configured codec's encoder holds before emitting the oldest, each
	// taken a microtask after encode() as a hardware encoder takes it. Infinite holds every picture
	// until flush, as Firefox's software H.264 does under realtime latency.
	static delay: (codec: string) => number = () => Number.POSITIVE_INFINITY;

	state: CodecState = "unconfigured";
	encodeQueueSize = 0;
	// An accessor, like WebCodecs' event handler attribute, so the prototype reports it.
	#ondequeue: (() => void) | null = null;
	get ondequeue(): (() => void) | null {
		return this.#ondequeue;
	}
	set ondequeue(handler: (() => void) | null) {
		this.#ondequeue = handler;
	}
	// Every config and encode option this instance took, oldest first.
	configs: VideoEncoderConfig[] = [];
	options: VideoEncoderEncodeOptions[] = [];
	#output: VideoEncoderInit["output"];
	#codec?: string;
	#error: VideoEncoderInit["error"];
	// Whether the last configure only changed the bitrate, so the next picture shows its cost.
	#retuned = false;
	#showsRetune?: number;
	// Probe pictures taken but not yet emitted, and whether any came out.
	#held: number[] = [];
	#emitted = false;

	constructor(init: VideoEncoderInit) {
		this.#output = init.output;
		this.#error = init.error;
		FakeVideoEncoder.instances.push(this);
	}

	fail(error: Error): void {
		this.state = "closed";
		this.#error(error as DOMException);
	}

	static async isConfigSupported(config: VideoEncoderConfig): Promise<{ supported: boolean }> {
		FakeVideoEncoder.probes++;
		// Pretend the GPU takes a while, like a real probe under load.
		await sleep(Duration.millis(5));

		const supported =
			config.codec.startsWith("avc1") &&
			(config.framerate === undefined || config.framerate > 0) &&
			(config.bitrateMode !== "quantizer" || FakeVideoEncoder.quantizer !== "refused");
		if (supported)
			FakeVideoEncoder.accepted.push({ codec: config.codec, width: config.width, height: config.height });
		return { supported };
	}

	configure(config: VideoEncoderConfig): void {
		// As browsers do: a bitrate must be positive.
		if (config.bitrate === 0) throw new TypeError("invalid bitrate");
		this.#retuned = this.state === "configured";
		this.state = "configured";
		this.#codec = config.codec;
		this.configs.push(config);
	}

	encode(frame: unknown, options: VideoEncoderEncodeOptions): void {
		this.options.push(options);
		if (!(frame instanceof FakeVideoFrame)) {
			const { timestamp } = frame as VideoFrame;
			const byteLength = FakeVideoEncoder.size;
			if (byteLength === undefined) return;
			const chunk = { type: options.keyFrame ? "key" : "delta", timestamp, byteLength, copyTo: () => {} };
			this.#output(chunk as never, {} as never);
			return;
		}
		if (this.#retuned) this.#showsRetune = frame.timestamp;
		const delay = FakeVideoEncoder.delay(this.#codec ?? "");
		if (!Number.isFinite(delay)) return;
		this.encodeQueueSize++;
		queueMicrotask(() => {
			if (this.state !== "configured") return;
			this.encodeQueueSize--;
			this.#held.push(frame.timestamp);
			const oldest = this.#held.length > delay ? this.#held.shift() : undefined;
			if (oldest !== undefined) this.#emit(oldest);
			this.ondequeue?.();
		});
	}

	// Only the probe flushes, so only it sees an output; the live encoder holds every frame.
	async flush(): Promise<void> {
		// Take every queued picture first, then emit what the encoder still holds.
		await null;
		for (const timestamp of this.#held.splice(0)) this.#emit(timestamp);
		if (!this.#emitted) {
			this.#emit(0);
			const retuned = this.#showsRetune;
			if (retuned !== undefined) this.#emit(retuned, FakeVideoEncoder.rekeys ? "key" : "delta");
		}
		if (this.#codec && FakeVideoEncoder.reorders(this.#codec)) {
			for (const timestamp of [66_666, 33_333]) this.#emit(timestamp, "delta");
		}
		this.#emitted = false;
	}

	#emit(timestamp: number, type: "key" | "delta" = "key"): void {
		this.#emitted = true;
		const codec = this.#codec && FakeVideoEncoder.report(this.#codec);
		// A slice NAL unit behind an Annex B start code, or behind Safari's four-byte big-endian length.
		const size = this.#codec ? FakeVideoEncoder.lengthPrefixed(this.#codec) : undefined;
		const data = size === undefined ? new Uint8Array([0, 0, 0, 1, 0x26, 0x01]) : new Uint8Array(4 + size);
		if (size !== undefined) {
			new DataView(data.buffer).setUint32(0, size);
			data.set([0x26, 0x01], 4);
		}
		const description = size === undefined ? undefined : new Uint8Array([1]);
		// A keyframe that halves every 6 QP when the encoder honors a quantizer.
		const quantizer = this.options.at(-1)?.avc?.quantizer;
		const padding =
			FakeVideoEncoder.quantizer === "honored" && quantizer != null
				? Math.round(100_000 * 2 ** (-quantizer / 6))
				: 0;
		const chunk = {
			type,
			timestamp,
			byteLength: data.byteLength + padding,
			copyTo: (dest: Uint8Array) => dest.set(data),
		};
		const config = this.configs.at(-1);
		const coded = config && FakeVideoEncoder.coded(config);
		const metadata = type === "key" && codec ? { decoderConfig: { codec, description, ...coded } } : {};
		this.#output(chunk as never, metadata as never);
	}

	close(): void {
		this.state = "closed";
	}
}

export class FakeVideoFrame {
	static all: FakeVideoFrame[] = [];
	codedWidth: number;
	codedHeight: number;
	displayWidth: number;
	displayHeight: number;
	rotation?: number;
	timestamp: number;
	closed = false;
	#pictures: FakeVideoFrame[];
	constructor(source?: FakeVideoFrame | number, init?: { timestamp?: number; rotation?: number } | FakeVideoFrame[]) {
		const original = typeof source === "number" ? undefined : source;
		const options = Array.isArray(init) ? undefined : init;
		this.codedWidth = original?.codedWidth ?? 1920;
		this.codedHeight = original?.codedHeight ?? 1080;
		this.displayWidth = original?.displayWidth ?? this.codedWidth;
		this.displayHeight = original?.displayHeight ?? this.codedHeight;
		const pictures = Array.isArray(init) ? init : undefined;
		this.rotation =
			options?.rotation === undefined ? original?.rotation : ((original?.rotation ?? 0) + options.rotation) % 360;
		this.timestamp = typeof source === "number" ? source : (options?.timestamp ?? original?.timestamp ?? 0);
		this.#pictures = pictures ?? (original instanceof FakeVideoFrame ? original.#pictures : FakeVideoFrame.all);
		this.#pictures.push(this);
	}
	clone(): FakeVideoFrame {
		if (this.closed) throw new Error("clone of a closed frame");
		return new FakeVideoFrame(this);
	}
	close(): void {
		this.closed = true;
	}
}
