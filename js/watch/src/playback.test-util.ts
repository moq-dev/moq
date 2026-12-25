/** Browser boundaries for a Manual-clock Player. No playout, selection or buffering policy lives here. */
import { Duration, Instant, now, sleep } from "@moq/clock";
import type { Message } from "./audio/render.ts";
import { Render } from "./audio/render-worklet.test-util.ts";
import { QUANTUM } from "./audio/replay.test-util.ts";

export const RATE = 48_000;
export const PACKET = 20;
export const DECODE = 4;
export const QUANTUM_MS = (QUANTUM * 1000) / RATE;

/** The output device under every {@link browser} context. */
export type Output = {
	/** How long it takes to sound what it reads, in ms. */
	latency: number;
	/** Whether `getOutputTimestamp()` trails by that latency, as Chrome's does and Safari's does not. */
	stamped: boolean;
	/** The render callback before that latency, in ms, which the context reports from the start. */
	base?: number;
};
let output: Output = { latency: 0, stamped: true };

// Each packet carries its place on the timeline as its level, never silent, repeating every ten seconds.
const LEVEL = { base: 0.1, step: 0.001, packets: 500 };
const level = (timestamp: number) =>
	LEVEL.base + LEVEL.step * (Math.round(timestamp / (PACKET * 1000)) % LEVEL.packets);

/** The media time in ms, to the packet, that a rendered sample came from. */
export const mediaOf = (sample: number) => Math.round((sample - LEVEL.base) / LEVEL.step) * PACKET;

class FakeContext extends EventTarget {
	state: AudioContextState = "running";
	readonly destination = {};
	currentTime = 0;
	get baseLatency() {
		return (output.base ?? 0) / 1000;
	}
	get outputLatency() {
		return output.latency / 1000;
	}
	readonly sampleRate = RATE;
	readonly audioWorklet = { addModule: async () => {} };
	getOutputTimestamp() {
		const contextTime = Math.max(
			0,
			this.currentTime - (output.stamped ? this.baseLatency + this.outputLatency : 0),
		);
		return { contextTime, performanceTime: now().since(Instant.ZERO).asMillis() };
	}
	async suspend() {
		this.state = "suspended";
		this.dispatchEvent(new Event("statechange"));
	}
	async resume() {
		this.state = "running";
		this.dispatchEvent(new Event("statechange"));
	}
	async close() {
		this.state = "closed";
	}
}

class FakeGain {
	readonly context: FakeContext;
	connected = false;
	readonly gain = {
		value: 1,
		linearRampToValueAtTime(value: number) {
			this.value = value;
		},
		setValueAtTime(value: number) {
			this.value = value;
		},
		cancelScheduledValues() {},
	};
	constructor(context: FakeContext, options: GainOptions) {
		this.context = context;
		this.gain.value = options.gain ?? 1;
	}
	connect(destination: object) {
		this.connected = destination === this.context.destination;
	}
	disconnect() {
		this.connected = false;
	}
}

class AudioCodec {
	static async isConfigSupported(config: AudioDecoderConfig) {
		return { supported: true, config };
	}
	readonly init: AudioDecoderInit;
	constructor(init: AudioDecoderInit) {
		this.init = init;
	}
	state: CodecState = "unconfigured";
	#drained = false;
	configure() {
		this.state = "configured";
		this.#drained = false;
	}
	reset() {
		this.state = "unconfigured";
	}
	async flush() {
		// The libav fallback drains the codec until its next configuration.
		if (this.#drained) throw new Error("audio decoder already drained");
		this.#drained = true;
	}
	close() {
		this.state = "closed";
	}
	decode({ timestamp }: EncodedAudioChunkInit) {
		if (this.#drained) throw new Error("audio decoder already drained");
		this.init.output({
			timestamp,
			sampleRate: RATE,
			numberOfFrames: (RATE * PACKET) / 1000,
			numberOfChannels: 1,
			// The input never falls silent. Silent output is a real gap.
			copyTo: (plane: Float32Array) => plane.fill(level(timestamp)),
			close() {},
		} as unknown as AudioData);
	}
}

class Chunk {
	constructor(init: EncodedAudioChunkInit | EncodedVideoChunkInit) {
		Object.assign(this, init);
	}
}

/** Height identifies the rendition. The publisher tag survives even a rewind to identical PTS. */
class Picture {
	readonly timestamp: number;
	readonly displayWidth: number;
	readonly displayHeight: number;
	readonly publisher: number;
	constructor(timestamp: number, height: number, publisher: number) {
		this.timestamp = timestamp;
		this.displayWidth = (height * 16) / 9;
		this.displayHeight = height;
		this.publisher = publisher;
	}
	clone() {
		return new Picture(this.timestamp, this.displayHeight, this.publisher);
	}
	close() {}
}

/** Install WebCodecs, canvas refresh and the two ends of the real render processor's port. */
export function browser(transport: unknown, audioDelay?: Duration, device: Output = { latency: 0, stamped: true }) {
	output = device;
	const callbacks = new Map<number, FrameRequestCallback>();
	let id = 0;
	let worklet: FakeWorklet | undefined;
	let submitted: Instant | undefined;
	let decoded: Instant | undefined;
	let readings = 0;
	let painted: Picture | undefined;
	const draws: number[] = [];
	const inputs: number[][] = [];

	class FakeWorklet {
		readonly channels: Float32Array[];
		readonly context: FakeContext;
		output?: FakeGain;
		readonly render = new Render();
		readonly port = Object.assign(new EventTarget(), {
			start() {},
			postMessage: (data: Message) => {
				if (data.type === "clock" && data.timestamp !== undefined) readings++;
				this.render.port.onmessage?.({ data } as MessageEvent<Message>);
			},
		});
		constructor(context: FakeContext, _name: string, options: { outputChannelCount: number[] }) {
			this.channels = Array.from({ length: options.outputChannelCount[0] }, () => new Float32Array(QUANTUM));
			this.context = context;
		}
		connect(output: FakeGain) {
			this.output = output;
			worklet = this;
		}
		disconnect() {
			if (worklet === this) worklet = undefined;
		}
	}

	class DelayedAudioCodec extends AudioCodec {
		#last = Promise.resolve();
		override decode(chunk: EncodedAudioChunkInit) {
			this.#last = sleep(audioDelay ?? Duration.ZERO).then(() => {
				if (this.state === "configured") super.decode(chunk);
			});
		}
		override async flush() {
			await this.#last;
			await super.flush();
		}
	}

	class VideoCodec {
		static async isConfigSupported(config: VideoDecoderConfig) {
			return { supported: true, config };
		}
		readonly init: VideoDecoderInit;
		readonly inputs: number[] = [];
		state: CodecState = "unconfigured";
		#pending = new AbortController();
		#publisher?: number;
		constructor(init: VideoDecoderInit) {
			inputs.push(this.inputs);
			this.init = init;
		}
		configure() {
			this.state = "configured";
		}
		reset() {
			this.#pending.abort();
			this.#pending = new AbortController();
			this.#publisher = undefined;
			this.state = "unconfigured";
		}
		close() {
			this.reset();
			this.state = "closed";
		}
		#last = Promise.resolve();
		flush() {
			return this.#last;
		}
		decode({ type, data, timestamp }: EncodedVideoChunkInit) {
			const [height, publisher, key] = data as Uint8Array;
			if (this.state !== "configured" || (type === "key") !== !!key || (!key && this.#publisher !== publisher))
				throw new Error("unprimed video decoder");
			this.#publisher = publisher;
			this.inputs.push(timestamp);
			submitted ??= now();
			const { signal } = this.#pending;
			this.#last = sleep(Duration.millis(DECODE), { signal }).then(
				() => {
					if (signal.aborted) return;
					decoded ??= now();
					this.init.output(new Picture(timestamp, height * 10, publisher) as unknown as VideoFrame);
				},
				() => {},
			);
		}
	}

	const canvas = {
		getContext: () => ({
			canvas,
			save() {},
			restore() {},
			setTransform() {},
			fillRect() {
				painted = undefined;
			},
			drawImage(frame: Picture) {
				painted = frame;
				draws.push(frame.timestamp);
			},
		}),
	};

	const globals = {
		AudioContext: FakeContext,
		AudioWorkletNode: FakeWorklet,
		GainNode: FakeGain,
		AudioEncoder: class {},
		AudioDecoder: audioDelay ? DelayedAudioCodec : AudioCodec,
		VideoDecoder: VideoCodec,
		EncodedAudioChunk: Chunk,
		EncodedVideoChunk: Chunk,
		WebTransport: transport,
		currentTime: 0,
		document: new EventTarget(),
		requestAnimationFrame(fn: FrameRequestCallback) {
			callbacks.set(++id, fn);
			return id;
		},
		cancelAnimationFrame(key: number) {
			callbacks.delete(key);
		},
	};
	const saved = Object.keys(globals).map((key) => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const);
	for (const [key, value] of Object.entries(globals))
		Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });

	return {
		canvas: canvas as unknown as HTMLCanvasElement,
		get submitted() {
			return submitted;
		},
		get decoded() {
			return decoded;
		},
		get readings() {
			return readings;
		},
		refresh() {
			const pending = [...callbacks.values()];
			callbacks.clear();
			for (const fn of pending) fn(now().since(Instant.ZERO).asMillis());
			return painted;
		},
		draws,
		inputs,
		get painted() {
			return painted;
		},
		quantum() {
			if (!worklet?.output?.connected || worklet.context.state !== "running") return;
			const { context, render, port, channels } = worklet;
			Reflect.set(globalThis, "currentTime", context.currentTime);
			for (const channel of channels) channel.fill(0);
			render.process([], [channels], {});
			context.currentTime += QUANTUM / RATE;
			for (const data of render.sent.splice(0)) port.dispatchEvent(new MessageEvent("message", { data }));
			return worklet.output.gain.value > 0 ? channels[0] : undefined;
		},
		[Symbol.dispose]() {
			for (const [key, descriptor] of saved) {
				if (descriptor) Object.defineProperty(globalThis, key, descriptor);
				else Reflect.deleteProperty(globalThis, key);
			}
		},
	};
}
