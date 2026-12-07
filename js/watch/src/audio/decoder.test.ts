import { afterEach, beforeEach, describe, expect, it, mock, spyOn } from "bun:test";
import { readFileSync } from "node:fs";
import { Duration, now, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import * as Catalog from "@moq/hang/catalog";
import * as Container from "@moq/hang/container";
import * as Moq from "@moq/net";
import { Effect, Signal } from "@moq/signals";
import { hooks } from "../../../net/src/internal.ts";
import type { Broadcast } from "../broadcast.ts";
import { defined } from "../defined.test-util.ts";
import { DELAY_MAX, type Delay, STRETCH, Sync } from "../sync.ts";
import { Decoder as VideoDecoder } from "../video/decoder.ts";
import { Source as VideoSource } from "../video/source.ts";
import { waitFor } from "../wait-for.test-util.ts";
import { stubSupport } from "../webcodecs.test-util.ts";
import { AudioBuffer } from "./buffer.ts";
import type { Message, State, Terms } from "./render.ts";
import { AudioRingBuffer } from "./ring-buffer.ts";
import { Source } from "./source.ts";
import { Terminal } from "./terminal.ts";

// Bun cannot load the blob-URL worklet import.
mock.module("./render-worklet.ts?worklet", () => ({ default: async () => "blob:fake-render" }));
const { Decoder } = await import("./decoder.ts");

// Every context built, and a gate the worklet module load waits on.
let contexts: FakeContext[] = [];
let moduleLoaded: Promise<void> = Promise.resolve();

class FakeContext extends EventTarget {
	state: AudioContextState = "running";
	readonly currentTime = 0;
	readonly baseLatency = 0;
	readonly outputLatency = 0;
	readonly sampleRate: number;
	// No output position yet, so the ring plays without a clock.
	getOutputTimestamp(): AudioTimestamp {
		return { contextTime: 0, performanceTime: 0 };
	}
	readonly audioWorklet = { addModule: () => moduleLoaded };
	readonly calls = { suspend: 0, resume: 0, close: 0 };
	constructor(options: AudioContextOptions) {
		super();
		this.sampleRate = options.sampleRate ?? 48_000;
		contexts.push(this);
	}
	#transition(state: AudioContextState) {
		this.state = state;
		this.dispatchEvent(new Event("statechange"));
	}
	suspend = async () => {
		this.calls.suspend++;
		this.#transition("suspended");
	};
	resume = async () => {
		this.calls.resume++;
		this.#transition("running");
	};
	close = async () => {
		this.calls.close++;
		this.#transition("closed");
	};
}

// Every worklet built.
let worklets: FakeWorklet[] = [];

// The render worklet's side of the port, synchronous: each message applies to a real ring, and
// every quantum read reports the ring's state back, the way `render-worklet.ts` does. It takes no
// clock readings, so the ring decides on its buffer alone.
class FakeWorklet {
	ring?: AudioRingBuffer;
	end?: number;
	// The terms the ring was last given, in ms.
	terms?: Terms;
	readonly context: FakeContext;
	#epoch = 0;
	#playing = true;
	readonly port = Object.assign(new EventTarget(), {
		postMessage: (msg: Message) => {
			if (msg.type === "init" || msg.type === "latency") this.terms = { latency: msg.latency, bound: msg.bound };
			if (msg.type === "init") {
				this.ring = new AudioRingBuffer(msg);
				this.#playing = msg.playing ?? true;
			} else if (msg.type === "data") this.ring?.write(msg.timestamp, msg.data);
			else if (msg.type === "received") this.ring?.received(msg.end);
			else if (msg.type === "latency") this.ring?.setLatency(msg.latency, msg);
			else if (msg.type === "truncate") this.ring?.truncate(msg.timestamp);
			else if (msg.type === "end") {
				this.end = msg.timestamp;
				this.ring?.end(msg.timestamp);
			} else if (msg.type === "reset") {
				if (msg.next) this.ring?.next();
				else this.ring?.reset();
				this.#epoch = msg.epoch;
				this.#playing = msg.playing ?? true;
			} else if (msg.type === "playing" && msg.epoch === this.#epoch) this.#playing = msg.playing;
		},
		start() {},
	});
	constructor(context: FakeContext) {
		this.context = context;
		worklets.push(this);
	}
	get stalled(): boolean {
		return this.ring?.stalled ?? true;
	}
	get playing(): boolean {
		return this.#playing;
	}
	get length(): number {
		return this.ring?.length ?? 0;
	}
	get skips(): number {
		return this.ring?.skips ?? 0;
	}
	// Render one quantum and report the ring's state back to the main thread.
	read(output: Float32Array[]): number {
		const ring = this.ring;
		if (!ring) return 0;
		const read = this.#playing ? ring.read(output) : 0;
		const state: State = {
			type: "state",
			timestamp: ring.timestamp,
			time: 0,
			stalled: ring.stalled,
			anchored: ring.anchored,
			underruns: ring.underruns,
			skips: ring.skips,
			trimmed: ring.trimmed,
			accelerated: ring.accelerated,
			silent: ring.silent,
			epoch: this.#epoch,
		};
		this.port.dispatchEvent(new MessageEvent("message", { data: state }));
		return read;
	}
	disconnect() {}
}

class FakeData {
	readonly sampleRate = 48_000;
	readonly numberOfChannels = 2;
	readonly numberOfFrames = 960;
	readonly timestamp: number;
	constructor(timestamp: number) {
		this.timestamp = timestamp;
	}
	copyTo() {}
	close() {}
}

type Read = Container.Read;

let frameTimestamp = 0;
function frame(): Extract<Read, { kind: "frame" }> {
	frameTimestamp += 20_000;
	return {
		kind: "frame",
		group: 0n,
		frame: {
			arrival: now(),
			timestamp: Duration.micros(frameTimestamp),
			payload: new Uint8Array([1]),
			keyframe: true,
		},
	};
}

const globals = [
	"AudioContext",
	"AudioWorkletNode",
	"AudioDecoder",
	"AudioEncoder",
	"EncodedAudioChunk",
	"document",
] as const;
const originals = new Map<string, PropertyDescriptor | undefined>();
let codecs = 0;
let codecErrors: AudioDecoderInit["error"][] = [];
// Thrown by the next `decode`, as WebCodecs does synchronously for a chunk it refuses.
let decodeThrows: Error | undefined;
// Thrown by the next `configure`, as WebCodecs does for a config it cannot set up.
let configureThrows: Error | undefined;
let deferAudioOutput = false;
let pendingAudio: (() => void)[] = [];
let audioInputs: number[] = [];
let audioConfigs: AudioDecoderConfig[] = [];
let audioChunks: EncodedAudioChunkInit[] = [];
// The stub decoder's answer to the source's support probe.
let audioSupport: (config: AudioDecoderConfig) => Promise<boolean>;

beforeEach(() => {
	audioSupport = async () => true;
	frameTimestamp = 0;
	codecs = 0;
	codecErrors = [];
	decodeThrows = undefined;
	configureThrows = undefined;
	deferAudioOutput = false;
	pendingAudio = [];
	audioInputs = [];
	audioConfigs = [];
	audioChunks = [];
	contexts = [];
	worklets = [];
	moduleLoaded = Promise.resolve();
	for (const name of globals) originals.set(name, Object.getOwnPropertyDescriptor(globalThis, name));

	class Codec {
		static async isConfigSupported(config: AudioDecoderConfig) {
			return { supported: await audioSupport(config), config };
		}
		state = "configured";
		needsKey = true;
		readonly init: AudioDecoderInit;
		constructor(init: AudioDecoderInit) {
			this.init = init;
			codecErrors.push(init.error);
			codecs++;
		}
		configure(config: AudioDecoderConfig) {
			if (configureThrows) throw configureThrows;
			audioConfigs.push(config);
			this.needsKey = true;
		}
		reset() {
			this.needsKey = true;
			pendingAudio = [];
		}
		// Like WebCodecs, a flush emits every frame still inside the decoder.
		async flush() {
			for (const emit of pendingAudio.splice(0)) emit();
		}
		decode(chunk: { timestamp: number; type: EncodedAudioChunkType }) {
			if (decodeThrows) throw decodeThrows;
			if (this.needsKey && chunk.type !== "key") throw new DOMException("key chunk required", "DataError");
			this.needsKey = false;
			audioInputs.push(chunk.timestamp);
			const emit = () => this.init.output(new FakeData(chunk.timestamp) as unknown as AudioData);
			if (deferAudioOutput) pendingAudio.push(emit);
			else emit();
		}
		close() {
			this.state = "closed";
		}
	}
	const chunk = class {
		readonly timestamp: number;
		readonly type: EncodedAudioChunkType;
		constructor(init: EncodedAudioChunkInit) {
			audioChunks.push(init);
			this.timestamp = init.timestamp;
			this.type = init.type;
		}
	};

	const values = {
		AudioContext: FakeContext,
		AudioWorkletNode: FakeWorklet,
		AudioDecoder: Codec,
		AudioEncoder: class {},
		EncodedAudioChunk: chunk,
		// Gesture.unlock listens here while a context is suspended.
		document: new EventTarget(),
	};
	for (const name of globals) Object.defineProperty(globalThis, name, { configurable: true, value: values[name] });
});

afterEach(() => {
	for (const name of globals) {
		const original = originals.get(name);
		if (original) Object.defineProperty(globalThis, name, original);
		else Reflect.deleteProperty(globalThis, name);
	}
	mock.restore();
});

// Hands frames to whichever container consumer is reading, and ends a consumer's reads on close or
// once the publisher finishes the track. An Error stands in for a malformed read.
function feed() {
	let currentConsumer: Container.Consumer | undefined;
	const closed = new WeakSet<Container.Consumer>();
	const queue: (Read | Error)[] = [];
	const finished = new WeakSet<Container.Consumer>();
	// Consumers whose track ended unfinished, each throwing once it read everything queued.
	const aborted = new WeakMap<Container.Consumer, Error>();
	let waiter:
		| { consumer: Container.Consumer; resolve: (read: Read | undefined) => void; reject: (err: Error) => void }
		| undefined;

	spyOn(Container.Consumer.prototype, "next").mockImplementation(function (this: Container.Consumer) {
		currentConsumer = this;
		if (closed.has(this)) return Promise.resolve(undefined);
		const read = queue.shift();
		if (read instanceof Error) return Promise.reject(read);
		if (read || finished.has(this)) return Promise.resolve(read);
		const abort = aborted.get(this);
		if (abort) return Promise.reject(abort);
		return new Promise<Read | undefined>((resolve, reject) => {
			waiter = { consumer: this, resolve, reject };
		});
	});

	const close = Container.Consumer.prototype.close;
	spyOn(Container.Consumer.prototype, "close").mockImplementation(function (this: Container.Consumer) {
		closed.add(this);
		if (waiter?.consumer === this) {
			waiter.resolve(undefined);
			waiter = undefined;
		}
		close.call(this);
	});

	const push = (read: Read | Error) => {
		const current = waiter;
		waiter = undefined;
		if (!current) queue.push(read);
		else if (read instanceof Error) current.reject(read);
		else current.resolve(read);
	};
	// Finish the track the current consumer reads.
	const finish = () => {
		if (currentConsumer) finished.add(currentConsumer);
		waiter?.resolve(undefined);
		waiter = undefined;
	};
	// End the current consumer's track unfinished, without leaving the error queued for the next one.
	const abort = (err: Error) => {
		const current = waiter;
		waiter = undefined;
		if (current) current.reject(err);
		else if (currentConsumer) aborted.set(currentConsumer, err);
	};
	return {
		push,
		finish,
		abort,
		reading: () => waiter !== undefined,
		// Network arrivals can advance while next() is held behind decoder backpressure.
		buffered: (ranges: Container.BufferedRanges) => {
			if (!currentConsumer) throw new Error("consumer has not started");
			(currentConsumer.buffered as Signal<Container.BufferedRanges>).set(ranges);
		},
	};
}

async function play(initial: Delay, buffered = false, cmaf = false) {
	// These cases test timeline handover after the optional decoder has loaded.
	if (cmaf) await import("@moq/hang/cmaf");
	const { push, finish, abort, reading, buffered: queued } = feed();
	const truncate = spyOn(AudioRingBuffer.prototype, "truncate");
	const reset = spyOn(AudioRingBuffer.prototype, "reset");
	const insert = spyOn(AudioRingBuffer.prototype, "write");
	const wait = spyOn(AudioBuffer.prototype, "wait");
	// A full ring parks the decoder upstream. Both that and a reader waiting for more input
	// mean the fixture has processed everything it can at this playback position.
	const caughtUp = async () => {
		await waitFor(
			() =>
				reading() || decoder.out.error.peek() || Bun.peek.status(wait.mock.results.at(-1)?.value) === "pending",
			Boolean,
		);
	};

	let producer = new Moq.Broadcast.Producer();
	let consumer = producer.consume();
	const relativeBroadcast = mock(() => consumer);
	// Published, so finishing it declares the subscription's end as a publisher's FIN does. The
	// reads themselves come from `feed`.
	const publish = () =>
		defined(producer.createTrack("audio", { timescale: Moq.Time.Timescale.MILLI, maxAge: Container.MAX_AGE }));
	let track = publish();
	let audio = Catalog.AudioConfigSchema.parse({
		codec: "opus",
		container: { kind: "legacy" },
		sampleRate: 48_000,
		numberOfChannels: 2,
	});
	if (cmaf) {
		audio = Catalog.AudioConfigSchema.parse({
			...audio,
			container: {
				kind: "cmaf",
				init: JSON.parse(readFileSync(new URL("../../../hang/src/cmaf/fixtures.json", import.meta.url), "utf8"))
					.audioInit,
			},
		});
	}
	const catalog = new Signal<Catalog.Root>({ audio: { renditions: { audio } } });
	const enabled = new Signal(true);
	// The catalog broadcast's identity, identified by its `closed` handle.
	const active = new Signal({ closed: {} });
	const broadcast = new Signal<Broadcast | undefined>({
		in: { enabled, name: new Signal(Moq.Path.from("watched")) },
		out: { catalog, active },
		relativeBroadcast,
	} as unknown as Broadcast);

	const delay = new Signal<Delay>(initial);
	const source = new Source({ broadcast });
	const lookahead = new Signal(Duration.millis(buffered ? 1000 : 0));
	const stretch = new Signal(STRETCH);
	const sync = new Sync({ delay, lookahead, stretch });
	// The decoder's own switch, which a mute or pause turns off.
	const decoding = new Signal(true);
	const decoder = new Decoder({ source, sync, enabled: decoding });
	await waitFor(reading, Boolean);
	if (Duration.is(initial)) await waitFor(sync.out.delay, (value) => value.eq(initial));

	// Enough frames to get past the legacy decoder's warm-up, so a handover would truncate.
	const play = async (count = 6) => {
		const timestamps: number[] = [];
		for (let i = 0; i < count; i++) {
			const read = frame();
			timestamps.push(read.frame.timestamp.asMicros());
			push(read);
			await caughtUp();
		}
		return timestamps;
	};

	return {
		delay,
		lookahead,
		stretch,
		sync,
		push,
		caughtUp,
		// Finish the track the decoder reads, still serving its cache, and publish a fresh one for the
		// next subscription.
		finish: () => {
			finish();
			track.finish();
			producer.removeTrack("audio");
			track = publish();
		},
		finishTrack: () => {
			track.finish();
			finish();
		},
		// Drop the track's producer without finishing it, as a barge-in does, which resets the
		// subscription reading it, and publish a fresh one for the next subscription.
		abandon: () => {
			track.close();
			producer.removeTrack("audio");
			track = publish();
			abort(new Moq.Errors.Stream(Moq.StreamCode.Cancel));
		},
		queued,
		enabled,
		decoding,
		context: decoder.out.context,
		stalled: () => decoder.out.stalled.peek(),
		ended: () => decoder.out.ended.peek(),
		stats: () => decoder.out.stats.peek(),
		timestamp: () => decoder.out.timestamp.peek(),
		buffered: decoder.out.buffered,
		feedback: () => decoder.feedback(Moq.Path.from("watched")),
		error: decoder.out.error,
		stallSignal: decoder.out.stalled,
		play,
		// Remove the rendition from the catalog, then restore it.
		remove: () => catalog.set({}),
		// Point the player at another broadcast, one without audio.
		leave: () => {
			active.set({ closed: {} });
			catalog.set({});
		},
		// Keep the rendition in the catalog with `enabled: false`, as a muted publisher does.
		disable: () =>
			catalog.set({
				audio: { renditions: { audio: Catalog.AudioConfigSchema.parse({ ...audio, enabled: false }) } },
			}),
		// The rendition the source selected.
		track: () => source.out.track.peek(),
		restore: (patch: Record<string, unknown> = {}) =>
			catalog.set({ audio: { renditions: { audio: Catalog.AudioConfigSchema.parse({ ...audio, ...patch }) } } }),
		// Publish a catalog of these renditions, each the config with its patch applied.
		renditions: (patches: Record<string, Record<string, unknown>>) =>
			catalog.set({
				audio: {
					renditions: Object.fromEntries(
						Object.entries(patches).map(([id, patch]) => [
							id,
							Catalog.AudioConfigSchema.parse({ ...audio, ...patch }),
						]),
					),
				},
			}),
		// Point the `audio` rendition at a fresh track while the old one keeps publishing.
		move: () => {
			defined(
				producer.createTrack("audio-2", { timescale: Moq.Time.Timescale.MILLI, maxAge: Container.MAX_AGE }),
			);
			catalog.set({
				audio: { renditions: { audio: Catalog.AudioConfigSchema.parse({ ...audio, track: "audio-2" }) } },
			});
		},
		// Publish the next audio on a fresh track, under `id` and with `patch` applied to the config.
		successor: (id = "audio-2", patch: Record<string, unknown> = {}) => {
			producer.removeTrack("audio");
			track = defined(
				producer.createTrack("audio-2", { timescale: Moq.Time.Timescale.MILLI, maxAge: Container.MAX_AGE }),
			);
			catalog.set({
				audio: {
					renditions: { [id]: Catalog.AudioConfigSchema.parse({ ...audio, ...patch, track: "audio-2" }) },
				},
			});
		},
		// Serve another broadcast from the next subscription, its timeline starting over.
		replace: () => {
			consumer.close();
			producer.close();
			producer = new Moq.Broadcast.Producer();
			consumer = producer.consume();
			track = publish();
			frameTimestamp = 0;
		},
		// The resolved playout target.
		target: () => sync.out.delay.peek(),
		// The rings written to, and the timestamps of every frame that reached one.
		rings: () => worklets.filter((worklet) => worklet.ring && insert.mock.contexts.includes(worklet.ring)),
		inserted: () => insert.mock.calls.map(([timestamp]) => timestamp as number),
		// Each subscription resolves the rendition's broadcast once.
		subscriptions: () => relativeBroadcast.mock.calls.length,
		codecs: () => codecs,
		truncates: () => truncate.mock.calls.length,
		resets: () => reset.mock.calls.length,
		close() {
			decoder.close();
			sync.close();
			source.close();
			consumer.close();
			producer.close();
		},
	};
}

// Signals compare a write against the value it replaced, so a range changed in place after delivery
// is a change no subscriber hears about.
it("never changes the buffered ranges it already reported", async () => {
	const playback = await play(Duration.millis(100));
	const show = (ranges: Container.BufferedRanges) =>
		ranges.map((r) => `${r.start.asMicros()}-${r.end.asMicros()}`).join();
	const seen: [Container.BufferedRanges, string][] = [];
	const dispose = playback.buffered.subscribe((ranges) => seen.push([ranges, show(ranges)]));
	try {
		await playback.play(12);
		expect(seen.length).toBeGreaterThan(1);
		for (const [ranges, shown] of seen) expect(show(ranges)).toBe(shown);
		expect(show(playback.buffered.peek())).toBe(seen.at(-1)?.[1] ?? "");
	} finally {
		dispose();
		playback.close();
	}
});

for (const description of [undefined, "1190"]) {
	it(`passes AAC to WebCodecs as ${description ? "raw" : "ADTS"}`, async () => {
		const playback = await play(Duration.millis(100));
		try {
			playback.restore({ codec: "mp4a.40.2", sampleRate: 48_000, numberOfChannels: 2, description });
			await waitFor(
				() => audioConfigs.at(-1),
				(value) => value?.codec === "mp4a.40.2",
			);
			const config = audioConfigs.at(-1);
			expect(config?.codec).toBe("mp4a.40.2");
			expect(config?.description).toEqual(description ? new Uint8Array([0x11, 0x90]) : undefined);
			const packet = new Uint8Array(
				description ? [0x01, 0x52, 0xf2] : [0xff, 0xf1, 0x4c, 0x80, 0x01, 0x5f, 0xfc, 0x01, 0x52, 0xf2],
			);
			const read = frame();
			read.frame.payload = packet;
			playback.push(read);
			await waitFor(
				() => audioChunks.at(-1),
				(value) => value?.timestamp === read.frame.timestamp.asMicros(),
			);
			expect(audioChunks.at(-1)?.data).toEqual(packet);
		} finally {
			playback.close();
		}
	});
}

for (const cmaf of [false, true]) {
	it(`a ${cmaf ? "CMAF" : "legacy"} gap lands the codec outputs still pending before restarting it`, async () => {
		const clock = new Manual();
		const installed = clock.install();
		deferAudioOutput = true;
		const playback = await play(Duration.millis(100), true, cmaf);
		try {
			for (let n = 0; n < 6; n++) {
				playback.push({ ...frame(), group: n === 0 ? 0n : 1n });
				await playback.caughtUp();
			}
			expect(audioInputs).toHaveLength(6);
			expect(pendingAudio).toHaveLength(6);
			expect(playback.inserted()).toHaveLength(0);
			playback.push({ kind: "gap", timestamp: Duration.micros(140_000), duration: Duration.micros(20_000) });
			await waitFor(playback.inserted, (value) => value.length >= 6);
			// A starved decoder can hold everything since the last gap, which a reset alone would drop.
			expect(pendingAudio).toHaveLength(0);
			expect(playback.inserted()).toHaveLength(6);
			expect(playback.sync.playing.peek()).toBe(true);
		} finally {
			playback.close();
			installed.close();
		}
	});
}

it("decodes an audio packet inside a group after a gap", async () => {
	const playback = await play(Duration.millis(100));
	try {
		await playback.play();
		playback.push({ kind: "gap", timestamp: Duration.micros(20_000), duration: Duration.micros(40_000) });
		const next = frame();
		next.frame.keyframe = false;
		playback.push(next);
		await waitFor(playback.inserted, (value) => value.includes(next.frame.timestamp.asMicros()));
		expect(playback.inserted()).toContain(next.frame.timestamp.asMicros());
	} finally {
		playback.close();
	}
});

// The warmup the restarted decoder needs is the last frames before the gap, restamped to end where
// the frame after it starts, so it trims their output instead of the frame's.
it("re-primes the decoder on the warmup before a gap, so the frame after it plays", async () => {
	const playback = await play(Duration.millis(100));
	try {
		playback.restore({ warmup: 80 });
		await waitFor(playback.codecs, (value) => value >= 2);
		await playback.play();
		const played = audioChunks.length;
		const decoded = playback.feedback().audio?.decoded ?? 0;
		playback.push({
			kind: "gap",
			timestamp: Duration.micros(frameTimestamp + 20_000),
			duration: Duration.millis(100),
		});
		frameTimestamp += 100_000;
		const next = frame();
		playback.push({ ...next, group: 1n });
		await waitFor(playback.inserted, (value) => value.at(-1) === next.frame.timestamp.asMicros());
		const at = next.frame.timestamp.asMicros();
		expect(audioChunks.slice(played).map((chunk) => chunk.timestamp)).toEqual([
			at - 80_000,
			at - 60_000,
			at - 40_000,
			at - 20_000,
			at,
		]);
		expect(playback.inserted()).toContain(at);
		// The pre-roll's output is not counted as decoded again; only the frame after the gap is.
		expect(playback.feedback().audio?.decoded).toBe(decoded + 1);
	} finally {
		playback.close();
	}
});

// AAC frames state no duration, so the codec's frame length (1024 samples) is what the pre-roll covers.
it("re-primes an AAC decoder on frames that state no duration", async () => {
	const playback = await play(Duration.millis(100));
	try {
		playback.restore({ codec: "mp4a.40.2", sampleRate: 48_000, numberOfChannels: 2, warmup: 80 });
		await waitFor(
			() => audioConfigs.at(-1),
			(value) => value?.codec === "mp4a.40.2",
		);
		await playback.play();
		const played = audioChunks.length;
		playback.push({
			kind: "gap",
			timestamp: Duration.micros(frameTimestamp + 20_000),
			duration: Duration.millis(100),
		});
		frameTimestamp += 100_000;
		const next = frame();
		playback.push({ ...next, group: 1n });
		await waitFor(
			() => audioChunks.length,
			(value) => value >= played + 5,
		);
		// Four 21.3 ms frames cover the 80 ms warmup, ahead of the frame after the gap.
		const chunks = audioChunks.slice(played).map((chunk) => chunk.timestamp);
		expect(chunks).toHaveLength(5);
		expect(chunks.at(-1)).toBe(next.frame.timestamp.asMicros());
	} finally {
		playback.close();
	}
});

// A subscription's head arrives newest-first, one group per frame. Chrome's AudioDecoder stamps every
// output from its first input, so decoding the older frames after it shifts the rest of the track.
for (const cmaf of [false, true]) {
	it(`decodes a ${cmaf ? "CMAF" : "legacy"} buffered subscription head in timestamp order`, async () => {
		const playback = await play(Duration.millis(100), true, cmaf);
		try {
			for (const ms of [140, 120, 100, 80, 60, 40, 20, 0]) {
				frameTimestamp = (ms - 20) * 1000;
				playback.push({ ...frame(), group: BigInt(ms / 20) });
				await playback.caughtUp();
			}
			expect(playback.inserted()).toEqual([]);

			// The live edge moves on, so the head is complete and plays from its oldest frame, refilling
			// the 100 ms floor.
			frameTimestamp = 140_000;
			playback.push({ ...frame(), group: 8n });
			await waitFor(playback.inserted, (value) => value.length >= 5);
			expect(playback.inserted()).toEqual([0, 20_000, 40_000, 60_000, 80_000]);
		} finally {
			playback.close();
		}
	});

	// A buffered head above the decoded floor waits in the reorder buffer, not the consumer, until it
	// runs past the target. Those frames are what cover the part of the target held encoded.
	it(`starts a ${cmaf ? "CMAF" : "legacy"} buffered head held past a target above the floor`, async () => {
		const playback = await play(Duration.millis(1000), true, cmaf);
		try {
			const target = playback.target().asMillis();
			expect(target).toBeGreaterThan(500);
			while (frameTimestamp <= target * 1000 + 20_000) {
				playback.push(frame());
				await playback.caughtUp();
			}
			expect(playback.inserted()[0]).toBe(20_000);
		} finally {
			playback.close();
		}
	});

	// Pre-skip longer than the decoded floor discards every output the refill released toward it, so
	// the refill has to count what reaches the ring, not what it released.
	if (!cmaf) {
		it("starts a buffered Opus head whose pre-skip outlasts the floor", async () => {
			const playback = await play(Duration.millis(1000), true);
			try {
				// OpusHead, version 1, stereo, a 520 ms pre-skip of 24,960 samples: past the 500 ms floor, yet
				// within the head the harness covers, since it queues nothing behind a released batch.
				playback.restore({ description: "4f707573486561640102" + "8061" + "80bb0000" + "0000" + "00" });
				await waitFor(
					() => audioConfigs.at(-1),
					(value) => value?.description !== undefined,
				);
				const target = playback.target().asMillis();
				while (frameTimestamp <= (target + 2000) * 1000) {
					playback.push(frame());
					await playback.caughtUp();
				}
				// The first output to outlast the pre-skip lands at the start of the timeline.
				expect(playback.inserted()[0]).toBe(20_000);
			} finally {
				playback.close();
			}
		});
	}

	// Publishers keep timestamps moving forward across a declared end, so a later group restarts the
	// codec on the same timeline: the audio decoded before the end still plays and the clock holds.
	it(`keeps ${cmaf ? "CMAF" : "legacy"} PCM and the clock across a declared end`, async () => {
		const playback = await play(Duration.millis(500), false, cmaf);
		const reset = spyOn(playback.sync, "reset");
		const prime = spyOn(AudioDecoder.prototype, "reset");
		try {
			await playback.play(7);
			const ring = playback.rings().at(-1);
			if (!ring) throw new Error("missing audio ring");
			const held = ring.length;
			expect(held).toBe(7 * 960);

			playback.push({ kind: "end", group: 0n, end: Duration.micros(frameTimestamp + 20_000) });
			// The fresh encoder resumes 40 ms past the end, as a capture gap leaves it.
			frameTimestamp += 40_000;
			playback.push({ ...frame(), group: 1n });
			await waitFor(playback.inserted, (value) => value.at(-1) === frameTimestamp);

			expect(prime).toHaveBeenCalledTimes(1);
			expect(reset).not.toHaveBeenCalled();
			expect(playback.resets()).toBe(0);
			expect(playback.rings()).toEqual([ring]);
			// The gap stays silent between what was buffered and the resumed frame.
			expect(ring.length).toBe(held + 3 * 960);
			expect(playback.inserted().at(-1)).toBe(frameTimestamp);
		} finally {
			playback.close();
		}
	});

	it(`skips a ${cmaf ? "CMAF" : "legacy"} live subscription head older than its live edge`, async () => {
		const playback = await play(Duration.millis(100), false, cmaf);
		try {
			for (const ms of [140, 120, 100, 80, 60, 40, 20, 0, 160]) {
				frameTimestamp = (ms - 20) * 1000;
				playback.push({ ...frame(), group: BigInt(ms / 20) });
				await playback.caughtUp();
			}
			expect(playback.inserted()).toEqual([140_000, 160_000]);
		} finally {
			playback.close();
		}
	});
}

it("rejoins the clock after decoding returns from absence", async () => {
	const playback = await play(Duration.millis(100));
	const reanchor = spyOn(playback.sync, "reset");
	try {
		await playback.play(12);
		const [ring] = playback.rings();
		expect(ring.read([new Float32Array(128), new Float32Array(128)])).toBe(128);
		const close = spyOn(AudioDecoder.prototype, "close");
		playback.decoding.set(false);
		await waitFor(
			() => close.mock.calls.length,
			(value) => value > 0,
		);
		playback.decoding.set(true);
		await waitFor(playback.resets, (value) => value === 1);
		expect(playback.resets()).toBe(1);
		expect(ring.length).toBe(0);
		expect(reanchor).not.toHaveBeenCalled();
		await playback.play();
		expect(playback.rings()).toEqual([ring]);
	} finally {
		playback.close();
	}
});

describe("Decoder across a broadcast disable", () => {
	it("releases the graph when its broadcast is disabled and rebuilds on return", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play();
			const [context] = contexts;

			playback.enabled.set(false);
			await waitFor(
				() => context.calls.close,
				(value) => value === 1,
			);
			expect(context.calls.close).toBe(1);
			expect(playback.context.peek()).toBeUndefined();

			playback.enabled.set(true);
			await waitFor(
				() => contexts.length,
				(value) => value >= 2,
			);
			expect(contexts).toHaveLength(2);
			expect(contexts[1].state).toBe("running");
			expect(playback.context.peek()).toBe(contexts[1] as unknown as AudioContext);
		} finally {
			playback.close();
		}
	});
});

// The max the subscription's live join asks, as the decoder sets it.
function liveMax(subscription: Moq.Track.Subscription | undefined): Duration | null | undefined {
	const start = subscription?.ranges?.[0]?.start;
	return typeof start === "object" ? (start.live.max ?? Duration.ZERO) : undefined;
}

describe("Decoder across a delay change", () => {
	it("reaches back and trims the join for a catalog warmup no further than the delay cap", async () => {
		const trims = spyOn(Terminal.prototype, "clear");
		// The max delay each subscribe and update asked the publisher for, in order.
		const asked: (Duration | null | undefined)[] = [];
		const subscribe = Moq.Track.Consumer.prototype.subscribe;
		const update = Moq.Track.Subscriber.prototype.update;
		const subscribes = spyOn(Moq.Track.Consumer.prototype, "subscribe").mockImplementation(function (
			this: Moq.Track.Consumer,
			...args: Parameters<typeof subscribe>
		) {
			asked.push(liveMax(args[0]));
			return subscribe.apply(this, args);
		});
		const updates = spyOn(Moq.Track.Subscriber.prototype, "update").mockImplementation(function (
			this: Moq.Track.Subscriber,
			...args: Parameters<typeof update>
		) {
			asked.push(liveMax(args[0]));
			return update.apply(this, args);
		});
		const playback = await play(Duration.millis(100));
		try {
			await playback.play();
			const base = asked.at(-1);
			if (!base) throw new Error("no subscription");
			playback.restore({ warmup: 3_600_000 });
			await waitFor(
				() => asked.at(-1),
				(value) => value?.eq(base.add(DELAY_MAX)) === true,
			);
			await playback.play();
			expect(asked.at(-1)).toEqual(base.add(DELAY_MAX));
			expect(trims.mock.calls.at(-1)?.[1]).toBe(DELAY_MAX.asMicros());
		} finally {
			trims.mockRestore();
			subscribes.mockRestore();
			updates.mockRestore();
			playback.close();
		}
	});

	for (const initial of [Duration.millis(100), "auto"] as const) {
		it(`keeps the subscription and ring when ${initial} becomes a number`, async () => {
			const playback = await play(initial);
			try {
				await playback.play();
				expect(playback.subscriptions()).toBe(1);
				expect(playback.codecs()).toBe(1);

				playback.delay.set(Duration.millis(120));
				await waitFor(playback.sync.out.delay, (value) => value.eq(Duration.millis(120)));
				await playback.play();

				expect(playback.subscriptions()).toBe(1);
				expect(playback.codecs()).toBe(1);
				expect(playback.truncates()).toBe(0);
				expect(playback.resets()).toBe(0);
			} finally {
				playback.close();
			}
		});
	}

	it("rebuilds on a switch to and from instant", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play();

			playback.delay.set("instant");
			await waitFor(playback.resets, (value) => value === 1);
			expect(playback.resets()).toBe(1);

			playback.delay.set(Duration.millis(100));
			await waitFor(playback.sync.out.delay, (value) => value.eq(Duration.millis(100)));
			await playback.play();

			expect(playback.subscriptions()).toBe(2);
			expect(playback.codecs()).toBe(2);
			// The replacement subscription drops whatever the ring still held from the first.
			expect(playback.truncates()).toBe(1);
		} finally {
			playback.close();
		}
	});
});

// Play a ring out the way the worklet does, one render quantum at a time, until it runs dry.
function drain(ring: FakeWorklet): number {
	const output = [new Float32Array(128), new Float32Array(128)];
	let total = 0;
	for (;;) {
		const read = ring.read(output);
		if (read === 0) return total;
		total += read;
	}
}

// Play a ring one quantum at a time, letting the decode loop catch up, until `done` holds.
async function playUntil(ring: FakeWorklet, done: () => boolean): Promise<void> {
	const output = [new Float32Array(128), new Float32Array(128)];
	while (!done()) {
		if (ring.read(output) === 0) throw new Error("the ring ran dry first");
		await yieldNow();
	}
}

// Like `drain`, but letting the decode loop catch up between quanta, as a paced buffered decode needs.
async function playOut(ring: FakeWorklet): Promise<number> {
	const output = [new Float32Array(128), new Float32Array(128)];
	let total = 0;
	for (;;) {
		const read = ring.read(output);
		// A zero read is terminal for this drain only after admitted decode work has run.
		await yieldNow();
		if (read === 0) return total;
		total += read;
	}
}

describe("Decoder across a rendition's absence", () => {
	it("discards an unfinished rendition's tail and keeps the graph for its return", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play(12);
			const [ring] = playback.rings();
			// The worklet reports the ring playing once it renders a quantum.
			expect(ring.read([new Float32Array(128), new Float32Array(128)])).toBe(128);
			expect(ring.stalled).toBe(false);

			playback.abandon();
			playback.remove();
			await waitFor(playback.track, (value) => value === undefined);
			await waitFor(playback.resets, (value) => value > 0);

			expect(contexts).toHaveLength(1);
			const [context] = contexts;
			expect(drain(ring)).toBe(0);
			expect(playback.truncates()).toBe(0);
			expect(playback.resets()).toBe(1);
			await waitFor(
				() => context.state,
				(value) => value === "suspended",
			);
			expect(context.calls.suspend).toBe(1);
			expect(context.state).toBe("suspended");

			playback.restore();
			await waitFor(
				() => context.state,
				(value) => value === "running",
			);
			expect(context.state).toBe("running");

			const before = playback.inserted().length;
			const timestamps = await playback.play(6);

			// One graph throughout; a rendition without warmup keeps its entire return.
			expect(contexts).toHaveLength(1);
			expect(context.calls.close).toBe(0);
			expect(playback.subscriptions()).toBe(2);
			expect(playback.rings()).toEqual([ring]);
			expect(playback.inserted().slice(before)).toEqual(timestamps);
		} finally {
			playback.close();
		}
	});

	it.each([false, true])("drains a finished track withdrawn with coalescing=%s", async (coalesced) => {
		const playback = await play(Duration.millis(100), true);
		try {
			await playback.play(12);
			const [ring] = playback.rings();
			expect(ring.read([new Float32Array(128), new Float32Array(128)])).toBe(128);
			for (let i = 0; i < 12; i++) playback.push(frame());
			await playback.caughtUp();
			const last = frameTimestamp;
			expect(audioInputs).not.toContain(last);
			playback.finishTrack();
			// The FIN reaches the subscription before the catalog update.
			await yieldNow();
			if (coalesced) playback.successor();
			else playback.remove();
			await waitFor(playback.track, (value) => value === (coalesced ? "audio-2" : undefined));
			await yieldNow();
			expect(playback.resets()).toBe(0);
			expect(playback.codecs()).toBe(1);
			expect(await playOut(ring)).toBeGreaterThan(0);
			expect(playback.inserted()).toContain(last);
			expect(ring.end).toBe(last + 20_000);
			if (coalesced) {
				await waitFor(playback.codecs, (value) => value === 2);
				const before = playback.inserted().length;
				// A buffered subscription needs to run past the 100ms floor before decoding.
				const timestamps = await playback.play(7);
				await waitFor(
					() => playback.inserted().length,
					(value) => value > before,
				);
				expect(playback.inserted()[before]).toBe(timestamps[0]);
			}
		} finally {
			playback.close();
		}
	});

	// Pointing a rendition at another track is a switch, not a withdrawal.
	it("plays the old track's tail until the same rendition's new track takes over", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play(12);
			const [ring] = playback.rings();
			expect(ring.read([new Float32Array(128), new Float32Array(128)])).toBe(128);
			playback.successor("audio");
			await waitFor(playback.subscriptions, (value) => value >= 2);
			expect(playback.track()).toBe("audio");
			expect(playback.resets()).toBe(0);
			expect(drain(ring)).toBeGreaterThan(0);

			// The new track takes over the same ring at its first frame.
			const timestamps = await playback.play(6);
			expect(playback.truncates()).toBe(1);
			expect(playback.inserted().slice(-timestamps.length)).toEqual(timestamps);
			expect(playback.rings()).toEqual([ring]);
		} finally {
			playback.close();
		}
	});

	// A clean finish declares where its audio ends, so a successor needing another graph starts beside
	// the old one rather than cutting the tail it still plays.
	it("plays a finished tail on its own graph while a reshaped successor starts", async () => {
		const playback = await play(Duration.millis(100), true);
		try {
			await playback.play(12);
			const [ring] = playback.rings();
			expect(ring.read([new Float32Array(128), new Float32Array(128)])).toBe(128);
			for (let i = 0; i < 12; i++) playback.push(frame());
			await playback.caughtUp();
			const last = frameTimestamp;
			playback.finishTrack();
			await yieldNow();
			playback.successor("audio-2", { numberOfChannels: 1 });
			// The decode loop flushes the finished track into the ring as it plays.
			await playUntil(ring, () => contexts.length === 2);
			const [old, next] = contexts;
			expect(old.calls.close).toBe(0);
			expect(playback.context.peek()).toBe(next as unknown as AudioContext);
			expect(playback.resets()).toBe(0);

			expect(await playOut(ring)).toBeGreaterThan(0);
			expect(playback.inserted()).toContain(last);
			expect(ring.end).toBe(last + 20_000);
			// Released once its tail has played.
			await waitFor(
				() => old.calls.close,
				(value) => value === 1,
			);
			expect(next.calls.close).toBe(0);

			const timestamps = await playback.play(7);
			await waitFor(
				() => playback.rings().length,
				(value) => value === 2,
			);
			const fresh = defined(playback.rings()[1]);
			expect(fresh.context).toBe(next);
			expect(fresh.ring?.channels).toBe(1);
			expect(playback.inserted()).toContain(timestamps[0]);
		} finally {
			playback.close();
		}
	});

	// A tail without a declared end ends where it was written, so its graph is released once it plays
	// out even if the successor never sends audio.
	it("releases a reshaped tail's graph once it plays out, with the successor still silent", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play(12);
			const [ring] = playback.rings();
			expect(ring.read([new Float32Array(128), new Float32Array(128)])).toBe(128);
			playback.successor("audio", { numberOfChannels: 1 });
			await waitFor(
				() => contexts.length,
				(value) => value === 2,
			);
			const [old, next] = contexts;
			expect(old.calls.close).toBe(0);
			expect(await playOut(ring)).toBeGreaterThan(0);
			await waitFor(
				() => old.calls.close,
				(value) => value === 1,
			);
			expect(next.calls.close).toBe(0);
			expect(playback.resets()).toBe(0);
		} finally {
			playback.close();
		}
	});

	// A short utterance abandoned below a buffered target never fills the decode gate, so its cut must
	// not wait for room to place what it holds.
	it("cuts a short abandoned utterance in buffered playback and opens the successor", async () => {
		const playback = await play(Duration.millis(2000), true);
		try {
			await playback.play(3);
			playback.abandon();
			playback.successor();
			await waitFor(playback.codecs, (value) => value === 2);
			expect(playback.track()).toBe("audio-2");
		} finally {
			playback.close();
		}
	});

	// A second group releases the held head into admission, which holds the loop short of the read that
	// would report the track's end, so the loop must hear the unfinished end there.
	it("cuts an utterance abandoned while admission holds its head in buffered playback", async () => {
		const playback = await play(Duration.millis(2000), true);
		try {
			await playback.play(3);
			const next = frame();
			next.group = 1n;
			playback.push(next);
			await playback.caughtUp();
			expect(playback.codecs()).toBe(1);
			playback.abandon();
			playback.successor();
			await waitFor(playback.codecs, (value) => value === 2);
			expect(playback.track()).toBe("audio-2");
		} finally {
			playback.close();
		}
	});

	// Removing the rendition during a declared pause idles the graph, but the reader it keeps can still
	// deliver a final clip, which must wake the graph though the ring still reports the pause's silence.
	it("resumes a graph idled during a pause when the removed rendition's reader delivers another clip", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play(12);
			const [ring] = playback.rings();
			const end = frameTimestamp + 20_000;
			playback.push({ kind: "end", group: 0n, end: Duration.micros(end) });
			await playback.caughtUp();
			expect(drain(ring)).toBeGreaterThan(0);
			await yieldNow();
			expect(ring.ring?.silent).toBe(true);

			playback.remove();
			const [context] = contexts;
			await waitFor(
				() => context.state,
				(value) => value === "suspended",
			);

			frameTimestamp = end + 100_000;
			const clip = frame();
			clip.group = 1n;
			playback.push(clip);
			await waitFor(
				() => context.state,
				(value) => value === "running",
			);
			expect(playback.inserted()).toContain(clip.frame.timestamp.asMicros());
		} finally {
			playback.close();
		}
	});

	// The ring still carries the outgoing track's declared end when the successor's held head is
	// abandoned, but that head followed the end, so it is dropped rather than played.
	it("drops a successor's held head abandoned after its predecessor's declared end", async () => {
		const playback = await play(Duration.millis(100), true);
		try {
			await playback.play(12);
			const [ring] = playback.rings();
			expect(ring.read([new Float32Array(128), new Float32Array(128)])).toBe(128);
			playback.push({ kind: "end", group: 0n, end: Duration.micros(frameTimestamp + 20_000) });
			// Admission releases the rest of the utterance, and then its end, as the ring plays.
			await playUntil(ring, () => ring.end !== undefined);
			playback.successor("audio");
			await waitFor(playback.subscriptions, (value) => value === 2);
			const held = [frame(), frame()];
			for (const read of held) {
				playback.push(read);
				await playback.caughtUp();
			}
			playback.abandon();
			// The predecessor's tail up to its declared end still plays, and the head never does.
			await yieldNow();
			expect(playback.resets()).toBe(0);
			expect(await playOut(ring)).toBeGreaterThan(0);
			playback.successor();
			await waitFor(playback.codecs, (value) => value === 3);
			for (const read of held) expect(audioInputs).not.toContain(read.frame.timestamp.asMicros());
		} finally {
			playback.close();
		}
	});

	// A rendition removed and then restored on another track, while the reader it kept still reads the
	// old one, switches to the new track rather than staying on the old reader.
	it("switches to the new track a removed rendition is restored on", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play(12);
			playback.remove();
			await waitFor(playback.track, (value) => value === undefined);
			playback.move();
			await waitFor(playback.codecs, (value) => value === 2);
			expect(playback.track()).toBe("audio");
		} finally {
			playback.close();
		}
	});

	// The source publishes a restored rendition's ID before its config, so the reader it kept waits
	// for the playback identity rather than cutting what it queued in between.
	it("keeps the reader of the only rendition removed and restored under the same ID", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play(12);
			const [ring] = playback.rings();
			expect(ring.read([new Float32Array(128), new Float32Array(128)])).toBe(128);
			playback.remove();
			await waitFor(playback.track, (value) => value === undefined);
			playback.restore();
			await waitFor(playback.track, (value) => value === "audio");
			await yieldNow();

			expect(playback.resets()).toBe(0);
			expect(playback.codecs()).toBe(1);
			expect(drain(ring)).toBeGreaterThan(0);
			const before = playback.inserted().length;
			const timestamps = await playback.play(6);
			expect(playback.inserted().slice(before)).toEqual(timestamps);
			expect(playback.codecs()).toBe(1);
		} finally {
			playback.close();
		}
	});

	// A predecessor's declared end still on the ring keeps no part of an abandoned successor playing:
	// the successor's head admission held is dropped and its reader ends, so the next turn opens.
	it("ends a successor abandoned while admission holds its head after a predecessor's declared end", async () => {
		const playback = await play(Duration.millis(2000), true);
		try {
			// Joined during a declared pause: the old track's end arrives without any of its audio.
			playback.push({ kind: "end", group: 0n, end: Duration.micros(frameTimestamp + 20_000) });
			await playback.caughtUp();
			await waitFor(
				() => playback.rings()[0]?.end ?? worklets[0]?.end,
				(value) => value !== undefined,
			);
			playback.successor("audio");
			await waitFor(playback.subscriptions, (value) => value === 2);
			const first = frame();
			const second = frame();
			second.group = 1n;
			playback.push(first);
			await playback.caughtUp();
			playback.push(second);
			await playback.caughtUp();
			playback.abandon();
			playback.successor();
			await waitFor(playback.codecs, (value) => value === 3);
		} finally {
			playback.close();
		}
	});

	// Closing the decoder releases a graph still playing a tail.
	it("releases a graph playing a tail when the decoder closes", async () => {
		const playback = await play(Duration.millis(100), true);
		try {
			await playback.play(12);
			const [ring] = playback.rings();
			expect(ring.read([new Float32Array(128), new Float32Array(128)])).toBe(128);
			for (let i = 0; i < 12; i++) playback.push(frame());
			await playback.caughtUp();
			playback.finishTrack();
			await yieldNow();
			playback.successor("audio-2", { numberOfChannels: 1 });
			await playUntil(ring, () => contexts.length === 2);
			expect(contexts[0].calls.close).toBe(0);
		} finally {
			playback.close();
		}
		expect(contexts.map((context) => context.calls.close)).toEqual([1, 1]);
	});

	// A barge-in's successor is a new rendition, so its support probe runs before the selection moves.
	it("cuts an abandoned track's audio while the successor's support probe is pending", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play(12);
			const [ring] = playback.rings();
			expect(ring.read([new Float32Array(128), new Float32Array(128)])).toBe(128);
			audioSupport = () => new Promise(() => {});
			playback.abandon();
			playback.successor();
			await waitFor(playback.resets, (value) => value > 0);
			expect(playback.track()).toBe("audio");
			expect(drain(ring)).toBe(0);
		} finally {
			playback.close();
		}
	});

	it("cuts an abandoned track's audio when the catalog coalesces straight to the successor", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play(12);
			const [ring] = playback.rings();
			expect(ring.read([new Float32Array(128), new Float32Array(128)])).toBe(128);

			expect(playback.sync.out.reference.peek()).toBeDefined();
			playback.abandon();
			playback.successor();
			await waitFor(playback.track, (value) => value === "audio-2");
			await waitFor(playback.resets, (value) => value > 0);
			expect(drain(ring)).toBe(0);
			expect(playback.sync.out.reference.peek()).toBeUndefined();

			const before = playback.inserted().length;
			const timestamps = await playback.play(12);
			expect(playback.inserted().slice(before)).toEqual(timestamps);
			expect(drain(ring)).toBeGreaterThan(0);
			expect(playback.rings()).toEqual([ring]);
		} finally {
			playback.close();
		}
	});

	// The catalog alone cuts nothing: only the track's own end decides between draining and cutting.
	it("plays on through a removal and a restore while the successor's support probe is pending", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play(12);
			const [ring] = playback.rings();
			expect(ring.read([new Float32Array(128), new Float32Array(128)])).toBe(128);
			audioSupport = () => new Promise(() => {});
			playback.renditions({ "audio-2": { track: "audio-2" } });
			await yieldNow();
			expect(playback.track()).toBe("audio");
			playback.renditions({ audio: {}, "audio-2": { track: "audio-2" } });
			await yieldNow();

			// Nothing it queued was cut, and the same reader carries on.
			expect(drain(ring)).toBeGreaterThan(0);
			const before = playback.inserted().length;
			const timestamps = await playback.play(6);
			expect(playback.inserted().slice(before)).toEqual(timestamps);
			expect(playback.resets()).toBe(0);
			expect(playback.codecs()).toBe(1);
		} finally {
			playback.close();
		}
	});

	it("stops a rendition disabled while a support probe is pending, and reopens it once re-enabled", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play(12);
			const [ring] = playback.rings();
			expect(ring.read([new Float32Array(128), new Float32Array(128)])).toBe(128);
			audioSupport = () => new Promise(() => {});
			playback.renditions({ audio: { enabled: false }, "audio-2": { track: "audio-2" } });
			await waitFor(playback.resets, (value) => value > 0);
			expect(playback.track()).toBe("audio");
			expect(drain(ring)).toBe(0);

			playback.renditions({ audio: {}, "audio-2": { track: "audio-2" } });
			await waitFor(playback.codecs, (value) => value === 2);
			const before = playback.inserted().length;
			const timestamps = await playback.play(6);
			expect(playback.inserted().slice(before)).toEqual(timestamps);
		} finally {
			playback.close();
		}
	});

	// Back-to-back presses: the next utterance arrives while the last one's tail still plays, which
	// must neither flush that tail, pause it behind a clock reset, nor stall.
	for (const buffered of [false, true]) {
		it(`follows a declared end straight into the next utterance without a stall${buffered ? " (buffered)" : ""}`, async () => {
			const playback = await play(Duration.millis(100), buffered);
			const reanchor = spyOn(playback.sync, "reset");
			try {
				await playback.play(12);
				const [ring] = playback.rings();
				expect(ring.read([new Float32Array(128), new Float32Array(128)])).toBe(128);
				const end = frameTimestamp + 20_000;
				playback.push({ kind: "end", group: 0n, end: Duration.micros(end) });
				for (let i = 0; i < 6; i++) {
					const read = frame();
					read.group = 1n;
					playback.push(read);
					await playback.caughtUp();
				}
				expect(playback.resets()).toBe(0);
				expect(reanchor).not.toHaveBeenCalled();
				playback.push({ kind: "end", group: 1n, end: Duration.micros(frameTimestamp + 20_000) });
				await playback.caughtUp();
				expect(await playOut(ring)).toBeGreaterThan(0);
				// Draining declared silence should leave the subscription and stall counters unchanged.
				await yieldNow();
				expect(playback.subscriptions()).toBe(1);
				expect(playback.stats()).toMatchObject({ underruns: 0, stalls: 0 });
			} finally {
				playback.close();
			}
		});
	}

	it("deselects a disabled rendition and resubscribes once it is re-enabled", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play(12);
			const [ring] = playback.rings();
			playback.disable();
			await waitFor(playback.track, (value) => value === undefined);
			await waitFor(playback.resets, (value) => value > 0);
			expect(playback.track()).toBeUndefined();
			expect(drain(ring)).toBe(0);

			playback.restore();
			await waitFor(playback.track, (value) => value === "audio");
			expect(playback.track()).toBe("audio");
			await playback.play(6);
			expect(playback.subscriptions()).toBe(2);
		} finally {
			playback.close();
		}
	});

	// Disabling stops a rendition at once: only removal lets a clean finish drain, as in moq-cli.
	it("cuts a cleanly finished track's tail when its rendition is disabled", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play(12);
			const [ring] = playback.rings();
			expect(ring.read([new Float32Array(128), new Float32Array(128)])).toBe(128);
			playback.finishTrack();
			await waitFor(
				() => ring.end,
				(value) => value !== undefined,
			);
			playback.disable();
			await waitFor(playback.track, (value) => value === undefined);
			await waitFor(playback.resets, (value) => value > 0);
			expect(drain(ring)).toBe(0);
		} finally {
			playback.close();
		}
	});

	// The publisher declared where the audio ends, so a disable plays it out to there.
	it("plays a disabled rendition's audio out to an explicit media end", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play(12);
			const [ring] = playback.rings();
			expect(ring.read([new Float32Array(128), new Float32Array(128)])).toBe(128);
			playback.push({ kind: "end", group: 0n, end: Duration.micros(frameTimestamp + 20_000) });
			await playback.caughtUp();
			playback.finishTrack();
			await yieldNow();
			playback.disable();
			await waitFor(playback.track, (value) => value === undefined);
			await yieldNow();
			expect(playback.resets()).toBe(0);
			expect(drain(ring)).toBeGreaterThan(0);
		} finally {
			playback.close();
		}
	});

	// A push-to-talk publisher stays enabled and declares where each utterance ends. The silence that
	// follows is intentional: no stall, no underrun, the context keeps running for its comfort noise,
	// and the next utterance plays on the same subscription.
	it("plays through a declared silence on one subscription without a stall or underrun", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play(12);
			const [ring] = playback.rings();
			const end = frameTimestamp + 20_000;
			playback.push({ kind: "end", group: 0n, end: Duration.micros(end) });
			await playback.caughtUp();
			expect(drain(ring)).toBeGreaterThan(0);
			// Declared silence should keep the decoder from reporting a stall.
			await yieldNow();
			expect(ring.ring?.silent).toBe(true);
			expect(playback.stalled()).toBe(false);
			expect(contexts[0].state).toBe("running");

			// The next utterance, five seconds on, from the publisher's next group.
			frameTimestamp = end + 5_000_000;
			for (let i = 0; i < 12; i++) {
				const read = frame();
				read.group = 1n;
				playback.push(read);
				await playback.caughtUp();
			}
			expect(playback.stalled()).toBe(false);
			playback.push({ kind: "end", group: 1n, end: Duration.micros(frameTimestamp + 20_000) });
			await playback.caughtUp();
			expect(drain(ring)).toBeGreaterThan(0);
			// Another declared end on the subscription should leave the stall counters unchanged.
			await yieldNow();

			expect(playback.subscriptions()).toBe(1);
			expect(playback.stats()).toMatchObject({ underruns: 0, stalls: 0 });
		} finally {
			playback.close();
		}
	});

	// A publisher that stops cleanly finishes the track instead of declaring an end.
	it("runs dry into silence at a finished track's end, and ends once the clock reaches it", async () => {
		const clock = new Manual();
		const installed = clock.install();
		deferAudioOutput = true;
		const playback = await play(Duration.millis(100));
		try {
			await playback.play(12);
			// The codec still holds the last frame when the track finishes.
			for (const emit of pendingAudio.splice(0, pendingAudio.length - 1)) emit();
			const [ring] = playback.rings();
			playback.finish();
			await waitFor(
				() => ring.end,
				(value) => value !== undefined,
			);
			expect(drain(ring)).toBeGreaterThan(0);
			// The drained tail should stay silent without a stall.
			await yieldNow();
			expect(ring.ring?.silent).toBe(true);
			expect(playback.stalled()).toBe(false);
			expect(playback.ended()).toBe(false);

			// Past the end, but not so far that the replacement continuing the timeline trails the clock
			// past the stretch bound, which a live replacement never does.
			await clock.advance(Duration.millis(300));
			expect(playback.ended()).toBe(true);
			expect(playback.stats()).toMatchObject({ underruns: 0, stalls: 0 });

			// A replacement on the same broadcast keeps the ring, but not the finished rendition's end:
			// running dry is a stall again.
			const inserted = playback.inserted().length;
			const codecs = playback.codecs();
			playback.restore({ container: { kind: "loc" } });
			await waitFor(playback.ended, (value) => value === false);
			await waitFor(playback.codecs, (value) => value > codecs);
			expect(playback.ended()).toBe(false);
			await playback.play(12);
			for (const emit of pendingAudio.splice(0)) emit();
			await waitFor(playback.inserted, (value) => value.length > inserted);
			expect(playback.rings()).toEqual([ring]);
			expect(drain(ring)).toBeGreaterThan(0);
			await waitFor(playback.stalled, (value) => Boolean(value));
			expect(ring.ring?.silent).toBe(false);
			expect(playback.stalled()).toBe(true);
		} finally {
			playback.close();
			installed.close();
		}
	});

	// The replacement can read its own declared end before the codec emits its first output, whose
	// takeover retires the predecessor's end but must keep the replacement's.
	it("keeps the end a replacement declared before its first output", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play(12);
			const [ring] = playback.rings();
			drain(ring);

			playback.restore({ container: { kind: "loc" } });
			await waitFor(playback.track, (value) => value === "audio");
			deferAudioOutput = true;
			await playback.play(3);
			playback.push({ kind: "end", group: 0n, end: Duration.micros(frameTimestamp + 20_000) });
			await playback.caughtUp();
			for (const emit of pendingAudio.splice(0)) emit();
			await waitFor(playback.truncates, (value) => value === 1);
			expect(playback.truncates()).toBe(1);
			expect(drain(ring)).toBeGreaterThan(0);
			// Draining the declared end should leave playback silent without stalling.
			await yieldNow();
			expect(ring.ring?.silent).toBe(true);
			expect(playback.stalled()).toBe(false);
		} finally {
			playback.close();
		}
	});

	// A replacement joining during a mute reads the end, then the next utterance retires it, both
	// before its first output, so the takeover has no end left to keep.
	it("drops the end a replacement's next utterance retired before its first output", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play(12);
			const [ring] = playback.rings();
			drain(ring);

			playback.restore({ container: { kind: "loc" } });
			await waitFor(playback.track, (value) => value === "audio");
			deferAudioOutput = true;
			playback.push({ kind: "end", group: 0n, end: Duration.micros(frameTimestamp + 20_000) });
			frameTimestamp += 40_000;
			for (let i = 0; i < 12; i++) playback.push({ ...frame(), group: 1n });
			await playback.caughtUp();
			for (const emit of pendingAudio.splice(0)) emit();
			await waitFor(playback.truncates, (value) => value === 1);
			expect(playback.truncates()).toBe(1);
			expect(drain(ring)).toBeGreaterThan(0);
			await waitFor(playback.stalled, (value) => Boolean(value));
			expect(ring.ring?.silent).toBe(false);
			expect(playback.stalled()).toBe(true);
		} finally {
			playback.close();
		}
	});

	// A finished track past the decoded floor yet short of the delay: decoding stops at the floor, so
	// startup has to learn of the finish from the subscription, not from the decode loop reaching it.
	it("starts buffered audio on a finished track past its floor and short of its delay, and ends", async () => {
		const clock = new Manual();
		const installed = clock.install();
		const playback = await play(Duration.millis(1000), true);
		try {
			await playback.play(30);
			playback.finish();
			await waitFor(playback.sync.playing, (value) => Boolean(value));
			const [ring] = playback.rings();
			await waitFor(() => ring.playing, Boolean);
			expect(await playOut(ring)).toBe(30 * 960);
			expect(playback.stalled()).toBe(false);

			await clock.advance(Duration.millis(2000));
			expect(playback.ended()).toBe(true);
		} finally {
			playback.close();
			installed.close();
		}
	});

	it("plays a different broadcast whose timeline starts behind the playhead", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play(12);
			const [ring] = playback.rings();
			expect(drain(ring)).toBeGreaterThan(0);

			playback.remove();
			await waitFor(playback.track, (value) => value === undefined);
			const reanchor = spyOn(Sync.prototype, "reset");
			playback.replace();
			playback.restore();
			await waitFor(playback.track, (value) => value === "audio");
			await playback.play(12);

			// The ring and the shared clock re-anchor on the new broadcast rather than discarding it as
			// already played.
			expect(reanchor).toHaveBeenCalledTimes(1);
			reanchor.mockRestore();
			expect(drain(ring)).toBeGreaterThan(0);
			expect(contexts).toHaveLength(1);
			expect(playback.rings()).toEqual([ring]);
		} finally {
			playback.close();
		}
	});

	// A publisher replays the audio it captured while nobody listened, so a viewer falling back to it
	// receives seconds of it behind the picture, in order over a WebSocket. Written to the ring, it
	// anchored playback there, and the ring skipped and re-stalled on each refill until it ran out.
	it("decodes a backlog behind the clock to warm the codec but plays from the live edge", async () => {
		const playback = await play(Duration.millis(50));
		const video = playback.sync.track({ target: new Signal<Duration | undefined>(undefined) });
		try {
			// The picture anchors the clock at the live edge, 3 s in.
			video.received(Duration.secs(3), now());
			const stale = [];
			for (let ms = 1000; ms < 1400; ms += 20) {
				frameTimestamp = (ms - 20) * 1000;
				playback.push({ ...frame(), group: BigInt(ms / 20) });
				stale.push(ms * 1000);
				await playback.caughtUp();
			}
			for (let ms = 3000; ms < 3200; ms += 20) {
				frameTimestamp = (ms - 20) * 1000;
				playback.push({ ...frame(), group: BigInt(ms / 20) });
				await playback.caughtUp();
			}
			expect(audioInputs.slice(0, stale.length)).toEqual(stale);
			const inserted = playback.inserted();
			expect(inserted.length).toBeGreaterThan(0);
			expect(Math.min(...inserted)).toBeGreaterThanOrEqual(3_000_000);
		} finally {
			video.close();
			playback.close();
		}
	});

	for (const [name, patch] of Object.entries({
		container: { container: { kind: "loc" } },
		codec: { codec: "mp4a.40.2" },
	})) {
		it(`keeps compatible PCM and Sync when the ${name} changes on the same identity`, async () => {
			const clock = new Manual();
			const installed = clock.install();
			const playback = await play(Duration.millis(100), true);
			const reset = spyOn(playback.sync, "reset");
			try {
				await playback.play(7);
				const ring = playback.rings().at(-1);
				if (!ring) throw new Error("missing audio ring");
				const held = ring.length;
				const reference = playback.sync.out.reference.peek();
				expect(held).toBeGreaterThan(0);
				playback.restore(patch);
				await waitFor(playback.codecs, (value) => value >= 2);
				expect(playback.subscriptions()).toBe(2);
				expect(playback.codecs()).toBe(2);
				expect(contexts).toHaveLength(1);
				expect(playback.rings()).toEqual([ring]);
				expect(ring.length).toBe(held);
				expect(playback.resets()).toBe(0);
				expect(reset).not.toHaveBeenCalled();
				expect(playback.sync.out.reference.peek()).toBe(reference);
				expect(ring.read([new Float32Array(960), new Float32Array(960)])).toBe(960);
				await playback.play();
				expect(reset).not.toHaveBeenCalled();
			} finally {
				playback.close();
				installed.close();
			}
		});
	}

	it("rebuilds the graph on a new channel count, playing the old one until the new audio starts", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play();
			const [ring] = playback.rings();
			playback.restore({ numberOfChannels: 1 });
			await waitFor(
				() => contexts.length,
				(value) => value >= 2,
			);

			expect(contexts).toHaveLength(2);
			expect(contexts[0].calls.close).toBe(0);
			// The new audio's first frame ends the old graph's tail where it starts.
			const timestamps = await playback.play();
			expect(ring.end).toBe(timestamps[0]);
			expect(drain(ring)).toBeGreaterThan(0);
			await waitFor(
				() => contexts[0].calls.close,
				(value) => value === 1,
			);
			expect(contexts[1].calls.close).toBe(0);
		} finally {
			playback.close();
		}
	});

	it("keeps the graph for a rendition at the rate the decoder already outputs", async () => {
		const playback = await play(Duration.millis(100));
		try {
			// Advertised at 24 kHz but decoded at 48 kHz (Opus on Chrome), so the graph settles at 48 kHz.
			playback.restore({ sampleRate: 24_000 });
			await waitFor(
				() => audioConfigs.at(-1),
				(value) => value?.sampleRate === 24_000,
			);
			await playback.play();
			const built = contexts.length;
			expect(contexts.at(-1)?.sampleRate).toBe(48_000);

			playback.restore({ sampleRate: 48_000 });
			// Returning to the native sample rate should leave the existing context in place.
			await yieldNow();
			expect(contexts).toHaveLength(built);
		} finally {
			playback.close();
		}
	});

	it("declares the silence of an end read before the worklet loads", async () => {
		let load = () => {};
		moduleLoaded = new Promise((resolve) => {
			load = resolve;
		});

		const playback = await play(Duration.millis(100));
		try {
			// A cold join during a mute: the first read is the marker.
			playback.push({ kind: "end", group: 0n, end: Duration.micros(frameTimestamp) });
			await playback.caughtUp();
			load();
			await waitFor(
				() => worklets.at(-1)?.ring,
				(value) => value !== undefined,
			);

			// No audio was written, so the ring is the latest worklet rather than one with inserts.
			const ring = worklets.at(-1);
			if (!ring) throw new Error("no worklet was built");
			expect(drain(ring)).toBe(0);
			await waitFor(playback.stalled, (value) => value === false);
			expect(ring.ring?.silent).toBe(true);
			expect(playback.stalled()).toBe(false);
		} finally {
			playback.close();
		}
	});

	it("decodes the frames that arrive before the worklet loads", async () => {
		let load = () => {};
		moduleLoaded = new Promise((resolve) => {
			load = resolve;
		});

		const playback = await play(Duration.millis(100));
		try {
			const timestamps = Array.from({ length: 6 }, () => {
				const read = frame();
				playback.push(read);
				return read.frame.timestamp.asMicros();
			});
			// The first received frame parks at the worklet; later frames remain queued behind it.
			await waitFor(playback.stats, (value) => (value?.frames ?? 0) > 0);
			expect(playback.inserted()).toEqual([]);

			load();
			await waitFor(playback.inserted, (value) => value.length >= timestamps.length);

			// Every frame reaches the ring once the worklet loads.
			expect(playback.inserted()).toEqual(timestamps);
		} finally {
			playback.close();
		}
	});
});

for (const cmaf of [false, true]) {
	it(`settles a buffered ${cmaf ? "CMAF" : "legacy"} rendition change with a stationary playhead`, async () => {
		const playback = await play(Duration.millis(100), true, cmaf);
		try {
			const timestamps = await playback.play(20);
			const before = playback.codecs();
			expect(before).toBe(1);
			// Nothing reads the ring, as with a muted AudioContext. Decode is held upstream.
			// The first frame past the last decoded one is the one blocked on backpressure. Earlier gaps
			// are the legacy decoder's dropped warm-up output.
			const last = Math.max(...playback.inserted());
			const held = timestamps.find((timestamp) => timestamp > last);
			expect(held).toBeDefined();
			playback.restore({ description: "4f707573486561640102000080bb0000000000" });
			await waitFor(playback.codecs, (value) => value === before + 1);
			expect(playback.codecs()).toBe(before + 1);
			// Releasing the retired loop's wait must not decode the frame it held.
			expect(playback.inserted()).not.toContain(held);
		} finally {
			playback.close();
		}
	});
}

// The gate keeps what the ring does not need yet encoded in the consumer, and that audio has arrived
// all the same, so the level the stretch steers on reaches past it.
it("counts the audio the consumer holds encoded toward the level", async () => {
	const received = spyOn(AudioRingBuffer.prototype, "received");
	const playback = await play(Duration.millis(1000));
	try {
		await playback.play(12);
		const reached = () => Math.max(...received.mock.calls.map(([end]) => end as number));
		// Past everything pushed, so only the consumer's ranges can reach this far.
		const held = frameTimestamp + 100_000;
		playback.queued([{ start: Duration.micros(frameTimestamp), end: Duration.micros(held) }]);
		await waitFor(reached, (value) => value === held);
		const before = reached();
		playback.queued([{ start: Duration.micros(frameTimestamp), end: Duration.micros(held + 500_000) }]);
		await waitFor(reached, (value) => value === held + 500_000);
		expect(reached() - before).toBe(500_000);
	} finally {
		playback.close();
	}
});

describe("Decoder stalls", () => {
	// Play a quantum, so the rendition is playing, then end it the given way and run the ring dry.
	async function stopAfterPlaying(stop: (playback: Awaited<ReturnType<typeof play>>) => Promise<void>) {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play(12);
			const [ring] = playback.rings();
			expect(ring.read([new Float32Array(128), new Float32Array(128)])).toBe(128);
			await waitFor(playback.stalled, (value) => value === false);
			expect(playback.stalled()).toBe(false);

			await stop(playback);
			drain(ring);
			await waitFor(() => ring.stalled, Boolean);
			return { stalls: playback.stats()?.stalls ?? 0, feedback: playback.feedback().audio?.stalls ?? 0 };
		} finally {
			playback.close();
		}
	}

	it("counts a playing rendition that runs dry", async () => {
		expect(await stopAfterPlaying(async () => {})).toEqual({ stalls: 1, feedback: 1 });
	});

	it("counts nothing once the rendition leaves the catalog", async () => {
		expect(
			await stopAfterPlaying(async (playback) => {
				playback.abandon();
				playback.remove();
				await waitFor(playback.track, (value) => value === undefined);
			}),
		).toEqual({ stalls: 0, feedback: 0 });
	});

	it("counts nothing once the rendition fails to decode", async () => {
		const counts = await stopAfterPlaying(async (playback) => {
			const failure = new DOMException("bad", "EncodingError");
			codecErrors.at(-1)?.(failure);
			await waitFor(playback.error, (value) => value === failure);
		});
		expect(counts).toEqual({ stalls: 0, feedback: 0 });
	});

	it("counts nothing after a switch to instant", async () => {
		expect(
			await stopAfterPlaying(async (playback) => {
				playback.delay.set("instant");
				await waitFor(playback.sync.out.instant, Boolean);
				await waitFor(playback.resets, (value) => value === 1);
			}),
		).toEqual({ stalls: 0, feedback: 0 });
	});

	it("counts nothing while the decoder is disabled", async () => {
		const close = spyOn(AudioDecoder.prototype, "close");
		expect(
			await stopAfterPlaying(async (playback) => {
				playback.decoding.set(false);
				await waitFor(
					() => close.mock.calls.length,
					(value) => value > 0,
				);
			}),
		).toEqual({ stalls: 0, feedback: 0 });
	});

	it("treats the return from instant as a startup", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play(12);
			const [ring] = playback.rings();
			ring.read([new Float32Array(128), new Float32Array(128)]);
			await waitFor(playback.stalled, (value) => value === false);
			playback.delay.set("instant");
			await waitFor(playback.sync.out.instant, (value) => Boolean(value));
			// The worklet keeps rendering the flushed ring, which reports it stalled.
			ring.read([new Float32Array(128), new Float32Array(128)]);
			await waitFor(playback.stalled, (value) => value === true);
			expect(playback.stalled()).toBe(true);
			// The ring waits for the returning rendition's first audio, which is no stall.
			playback.delay.set(Duration.millis(100));
			await waitFor(playback.sync.out.delay, (value) => value.eq(Duration.millis(100)));
			await playback.play(12);
			ring.read([new Float32Array(128), new Float32Array(128)]);
			// A returning rendition should leave the stall count at zero.
			await yieldNow();
			expect(playback.stats()?.stalls ?? 0).toBe(0);
		} finally {
			playback.close();
		}
	});

	it("clears the playhead and stall state with the ring that reported them", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play(12);
			const [ring] = playback.rings();
			ring.read([new Float32Array(128), new Float32Array(128)]);
			await waitFor(playback.timestamp, (value) => value !== undefined);
			await waitFor(playback.stallSignal, (value) => !value);
			expect(playback.timestamp()).toBeDefined();
			expect(playback.stalled()).toBe(false);

			playback.enabled.set(false);
			await waitFor(playback.timestamp, (value) => value === undefined);
			expect(playback.timestamp()).toBeUndefined();
			expect(playback.stalled()).toBe(true);
		} finally {
			playback.close();
		}
	});
});

describe("fatal decoder errors", () => {
	// A failure in the read loop, not a WebCodecs callback, must still reach `error` and release the
	// subscription, instead of leaving the player apparently live.
	for (const cmaf of [false, true]) {
		for (const failure of ["a malformed read", "a decode that throws"] as const) {
			it(`reports ${failure} on ${cmaf ? "CMAF" : "legacy"} and releases its subscription`, async () => {
				const close = spyOn(Moq.Track.Subscriber.prototype, "close");
				const playback = await play(Duration.millis(100), false, cmaf);
				try {
					await playback.play(2);
					const before = close.mock.calls.length;
					const error = new Error(failure);
					if (failure === "a malformed read") {
						playback.push(error);
					} else {
						decodeThrows = error;
						await playback.play(1);
					}
					await waitFor(playback.error, (value) => value === error);
					expect(playback.error.peek()).toBe(error);
					expect(close.mock.calls.length).toBeGreaterThan(before);
				} finally {
					playback.close();
					close.mockRestore();
				}
			});
		}
	}

	it("releases audio subscriptions and retains the failure until the source changes", async () => {
		const close = spyOn(Moq.Track.Subscriber.prototype, "close");
		const playback = await play(Duration.millis(100));
		try {
			await playback.play();
			const before = close.mock.calls.length;
			const failure = new DOMException("invalid encoded audio", "EncodingError");
			codecErrors.at(-1)?.(failure);
			await waitFor(playback.error, (value) => value === failure);
			expect(playback.error.peek()).toBe(failure);
			expect(close.mock.calls.length).toBeGreaterThan(before);
			playback.decoding.set(false);
			// Disabling decoding should leave the failed rendition latched.
			await yieldNow();
			playback.decoding.set(true);
			// Re-enabling decoding should leave the failed rendition latched.
			await yieldNow();
			const attempts = playback.subscriptions();
			expect(playback.error.peek()).toBe(failure);
			expect(playback.codecs()).toBe(1);
			playback.remove();
			await waitFor(playback.track, (value) => value === undefined);
			playback.replace();
			playback.restore();
			await waitFor(playback.error, (value) => value === undefined);
			expect(playback.error.peek()).toBeUndefined();
			expect(playback.subscriptions()).toBeGreaterThan(attempts);
		} finally {
			playback.close();
			close.mockRestore();
		}
	});

	it("clears the failure when a source without audio is selected while muted", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play();
			const failure = new DOMException("invalid encoded audio", "EncodingError");
			codecErrors.at(-1)?.(failure);
			await waitFor(playback.error, (value) => value === failure);
			playback.decoding.set(false);
			// Hiding the failed rendition should leave its error latched.
			await yieldNow();
			expect(playback.error.peek()).toBe(failure);
			playback.leave();
			await waitFor(playback.error, (value) => value === undefined);
			expect(playback.error.peek()).toBeUndefined();
		} finally {
			playback.close();
		}
	});

	it("keeps the failure while the same rendition is muted by its publisher", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play();
			const failure = new DOMException("invalid encoded audio", "EncodingError");
			codecErrors.at(-1)?.(failure);
			await waitFor(playback.error, (value) => value === failure);
			playback.disable();
			await waitFor(playback.track, (value) => value === undefined);
			playback.restore();
			// Restoring the same rendition should leave its failure latched.
			await yieldNow();
			expect(playback.error.peek()).toBe(failure);
			expect(playback.codecs()).toBe(1);
		} finally {
			playback.close();
		}
	});
});

// A manual clock installed at `ms`, so arrivals are stamped only as fast as a test advances it.
function manualAt(ms: number) {
	const clock = new Manual();
	clock.jump(Duration.millis(ms));
	return { advance: (by: number) => clock.advance(Duration.millis(by)), installed: clock.install() };
}

// A legacy container frame: the media timestamp, then one payload byte.
function legacyFrame(media: Duration): Moq.Group.Frame {
	const timestamp = Moq.Varint.encode(media.asMicros());
	const payload = new Uint8Array(timestamp.byteLength + 1);
	payload.set(timestamp, 0);
	return { payload, timestamp: Moq.Time.Timestamp.fromMicros(media.asMicros()) };
}

// A live "auto" playback reading real tracks through real container consumers on a manual clock.
// One 20ms Opus frame per group, flushed in runs of `burst`, so each run's first frame lands that
// much late. Each tick renders 20ms from the decoder's ring the way the worklet does. `priority` is
// what the decoder subscribes with.
async function livePlayback(burst: number, priority?: Signal<number>) {
	const FRAME = 20;
	const clock = manualAt(0);
	const insert = spyOn(AudioRingBuffer.prototype, "write");

	const audio = Catalog.AudioConfigSchema.parse({
		codec: "opus",
		container: { kind: "legacy" },
		sampleRate: 48_000,
		numberOfChannels: 2,
	});
	const catalog = new Signal<Catalog.Root>({ audio: { renditions: { audio } } });
	// The broadcast the rendition reads, which a `broadcast` override can move to another path.
	let producer = new Moq.Broadcast.Producer();
	const media = new Signal<Moq.Broadcast.Consumer>(producer.consume());
	const broadcast = new Signal<Broadcast | undefined>({
		in: { enabled: new Signal(true), name: new Signal(Moq.Path.from("watched")) },
		out: { catalog, active: new Signal({ closed: {} }) },
		relativeBroadcast: (effect: Effect) => effect.get(media),
	} as unknown as Broadcast);
	const source = new Source({ broadcast });
	const sync = new Sync({ delay: new Signal<Delay>("auto") });
	// Published before the decoder subscribes, since a broadcast with no request handler refuses
	// an unknown track.
	let track = defined(
		producer.createTrack("audio", { timescale: Moq.Time.Timescale.MILLI, maxAge: Container.MAX_AGE }),
	);
	const enabled = new Signal(true);
	const decoder = new Decoder({ source, sync, enabled, priority });

	const samples = (48_000 * FRAME) / 1000;
	const output = [new Float32Array(samples), new Float32Array(samples)];
	const counts = { inserted: 0, played: 0, silent: 0 };
	let frame = 0;
	let sequence = 0n;
	let held: number[] = [];
	let owed: Moq.Track.Requests | undefined;

	const ring = () => worklets.findLast((worklet) => worklet.ring && insert.mock.contexts.includes(worklet.ring));
	return {
		sync,
		enabled,
		error: decoder.out.error,
		// Lose one whole group without changing the following media timestamps or arrival cadence.
		// An open fill nobody serves stands in for a session's feed, which owes the group until the
		// reader gives up on it.
		async hole() {
			if (held.length) throw new Error("a hole needs an empty delivery burst");
			owed ??= track.requests();
			sequence++;
			frame++;
			await clock.advance(FRAME);
		},
		counts,
		ring,
		// The priority the publisher sees: the highest of the decoder's subscriptions to the track.
		get priority() {
			return track.subscription.peek()?.ranges?.[0]?.priority ?? 0;
		},
		get burst() {
			return burst;
		},
		set burst(value: number) {
			burst = value;
		},
		// Rename the rendition, publishing the rest of the timeline on the new track.
		rename(name: string, patch: Record<string, unknown> = {}) {
			track.finish();
			track.close();
			track = defined(
				producer.createTrack(name, { timescale: Moq.Time.Timescale.MILLI, maxAge: Container.MAX_AGE }),
			);
			sequence = 0n;
			catalog.set({ audio: { renditions: { [name]: Catalog.AudioConfigSchema.parse({ ...audio, ...patch }) } } });
		},
		// Serve the same rendition from another path, as a `broadcast` override does.
		move(path: string) {
			media.peek().close();
			producer = new Moq.Origin.Producer().route(Moq.Path.from(path), { hidden: true }).broadcast;
			track = defined(
				producer.createTrack("audio", { timescale: Moq.Time.Timescale.MILLI, maxAge: Container.MAX_AGE }),
			);
			sequence = 0n;
			media.set(producer.consume());
		},
		// Remove the rendition from the catalog.
		remove: () => catalog.set({}),
		// Drop the track's producer without finishing it.
		abandon: () => track.close(),
		// Publish every frame due through `until`, rendering 20ms per tick.
		async run(until: number) {
			for (let t = frame * FRAME; t <= until; t += FRAME) {
				await clock.advance(FRAME);
				for (; frame * FRAME <= t; frame++) {
					held.push(frame * FRAME);
					if (held.length < burst) continue;
					for (const timestamp of held) {
						const group = hooks.createEmpty(track, sequence++);
						group.writeFrame(legacyFrame(Duration.millis(timestamp)));
						group.finish();
					}
					held = [];
				}
				await clock.advance(0);

				const current = ring();
				if (!current || current.stalled) continue;
				const read = current.read(output);
				counts.played += read;
				if (read < samples) counts.silent++;
			}
			counts.inserted = insert.mock.calls.reduce((sum, [, data]) => sum + (data as Float32Array[])[0].length, 0);
		},
		async close() {
			owed?.close();
			decoder.close();
			source.close();
			sync.close();
			media.peek().close();
			producer.close();
			clock.installed.close();
		},
	};
}

// The arrival estimate and the ordered read are two subscriptions to one track, and the publisher
// sees the higher priority, so a drop reaches it only when both follow.
it("subscribes at the hang audio priority unless given one, and follows a change", async () => {
	const defaulted = await livePlayback(1);
	try {
		await defaulted.run(100);
		expect(defaulted.priority).toBe(Catalog.PRIORITY.audio);
	} finally {
		await defaulted.close();
	}

	const priority = new Signal(127);
	const playback = await livePlayback(1, priority);
	try {
		await playback.run(100);
		expect(playback.priority).toBe(127);
		priority.set(-128);
		await playback.run(200);
		expect(playback.priority).toBe(-128);
	} finally {
		await playback.close();
	}
});

it("a missing live group re-primes without clearing decoded PCM or resetting Sync", async () => {
	const playback = await livePlayback(1);
	const reset = spyOn(playback.sync, "reset");
	const prime = spyOn(AudioDecoder.prototype, "reset");
	try {
		await playback.run(1000);
		const ring = playback.ring();
		expect(ring?.stalled).toBe(false);
		const buffered = ring?.length;
		await playback.hole();
		expect(ring?.length).toBe(buffered);
		// A missing group is waited on for what the ring holds, as late audio could still play inside
		// it, and the ordered reader then reports the gap the decoder re-primes on.
		await playback.run(4000);
		expect(prime).toHaveBeenCalledTimes(1);
		expect(reset).not.toHaveBeenCalled();
		expect(playback.ring()).toBe(ring);
		expect(ring?.stalled).toBe(false);
		expect(playback.error.peek()).toBeUndefined();
	} finally {
		await playback.close();
	}
});

describe("Decoder across a rename or a pause", () => {
	// A codec change renames the audio track, and the replacement's consumer reads the same path.
	// Clearing the estimate at teardown and restarting it from the cold-start prior dropped the
	// shared "auto" delay and climbed back as the new track relearned the lateness, so the ring
	// skipped ahead on the drop and went silent refilling on each rise.
	it("keeps the delay, so the ring neither skips nor goes silent", async () => {
		// Flushed in runs of 12, so each run's first frame lands ~220ms late.
		const playback = await livePlayback(12);
		try {
			// Long enough for the estimate to settle on the lateness this path shows.
			await playback.run(20_000);
			const delay = playback.sync.out.delay.peek();
			expect(delay.asMillis()).toBeGreaterThan(200);
			const ring = playback.ring();
			const before = { silent: playback.counts.silent, skips: ring?.skips ?? 0 };
			let lowest = delay;
			const watch = new Effect();
			watch.watch(playback.sync.out.delay, (value) => {
				lowest = lowest.min(value);
			});

			playback.rename("audio/1");
			await playback.run(26_000);
			watch.close();

			const skips = (playback.ring()?.skips ?? 0) - before.skips;
			expect({ skips, silent: playback.counts.silent - before.silent }).toEqual({ skips: 0, silent: 0 });
			expect(playback.ring()).toBe(ring);
			expect(lowest.ge(delay)).toBe(true);
		} finally {
			await playback.close();
		}
	});

	// A pause stops the rendition and a resume subscribes again on the same path. Restarting its
	// estimate from the cold-start prior gave the first outage after the resume a tenth of the
	// histogram, so one late burst held the shared delay near a second.
	it("keeps the estimate across a pause, so one late burst after the resume does not raise the delay", async () => {
		const playback = await livePlayback(1);
		try {
			// Long enough for the estimate to settle on a path where every frame lands on time.
			await playback.run(20_000);
			const warm = playback.sync.out.delay.peek();

			playback.enabled.set(false);
			await playback.run(23_000);
			playback.enabled.set(true);
			// Past the join, so the outage below is measured as the path's.
			await playback.run(25_000);

			// One outage: 800ms of frames held back and flushed at once.
			playback.burst = 40;
			await playback.run(25_800);
			playback.burst = 1;
			await playback.run(28_000);

			expect(playback.sync.out.delay.peek().asMillis()).toBeLessThan(warm.asMillis() + 100);
		} finally {
			await playback.close();
		}
	});

	// Another path's arrivals say nothing about this one's, so a rendition read from elsewhere
	// learns its own estimate instead of inheriting the outgoing one.
	it("does not carry the delay to another path", async () => {
		const playback = await livePlayback(12);
		try {
			await playback.run(20_000);
			const warm = playback.sync.out.delay.peek();
			expect(warm.asMillis()).toBeGreaterThan(200);

			// The same media from another path, where every frame lands on time.
			playback.move("elsewhere");
			playback.burst = 1;
			await playback.run(22_000);

			expect(playback.sync.out.delay.peek().lt(warm)).toBe(true);
		} finally {
			await playback.close();
		}
	});

	// `configure` throws for the replacement's config after its consumer exists, so the failure
	// must still release the arrival estimate that consumer replaced.
	it("reports a replacement that fails to set up and stops holding the delay", async () => {
		const playback = await livePlayback(12);
		try {
			await playback.run(20_000);
			const warm = playback.sync.out.delay.peek();
			expect(warm.asMillis()).toBeGreaterThan(200);

			configureThrows = new TypeError("unsupported config");
			playback.rename("audio/1", { numberOfChannels: 1 });
			await waitFor(playback.error, (value) => value instanceof Error);
			await waitFor(playback.sync.out.delay, (value) => value.lt(warm));

			expect(playback.error.peek()).toBeInstanceOf(Error);
			expect(playback.sync.out.delay.peek().lt(warm)).toBe(true);
		} finally {
			await playback.close();
		}
	});

	it("stops holding the delay once a removed rendition's track ends", async () => {
		const playback = await livePlayback(12);
		try {
			await playback.run(20_000);
			const warm = playback.sync.out.delay.peek();
			expect(warm.asMillis()).toBeGreaterThan(200);

			playback.remove();
			playback.abandon();
			await waitFor(playback.sync.out.delay, (value) => value.lt(warm));

			expect(playback.sync.out.delay.peek().lt(warm)).toBe(true);
		} finally {
			await playback.close();
		}
	});
});

it("keeps audio's opening buffered while an enabled video track fills", async () => {
	const clock = new Manual();
	const installed = clock.install();
	const playback = await play(Duration.millis(100), true);
	const video = new Signal<{ start: Duration; end: Duration } | null>(null);
	const remove = playback.sync.track({ target: new Signal(Duration.millis(100)), startup: video });
	try {
		await playback.play(8);
		await clock.advance(Duration.ZERO);
		const ring = playback.rings()[0];
		expect(ring).toBeDefined();
		const opening = ring.ring?.timestamp;
		for (let i = 0; i < 5; i++) expect(ring.read([new Float32Array(960), new Float32Array(960)])).toBe(0);
		await clock.advance(Duration.millis(500));
		expect(ring.ring?.timestamp).toBe(opening);
		video.set({ start: Duration.millis(20), end: Duration.millis(120) });
		await clock.advance(Duration.ZERO);
		expect(ring.read([new Float32Array(960), new Float32Array(960)])).toBe(960);
		expect(ring.ring?.timestamp).toBe((opening ?? 0) + 20_000);
	} finally {
		remove.close();
		playback.close();
		installed.close();
	}
});

it("starts above the decoded audio floor without expanding PCM storage", async () => {
	const clock = new Manual();
	const installed = clock.install();
	const playback = await play(Duration.millis(1000), true);
	const video = new Signal<{ start: Duration; end: Duration } | null>(null);
	const remove = playback.sync.track({ target: new Signal(Duration.millis(1000)), startup: video });
	try {
		await playback.play(80);
		await clock.advance(Duration.ZERO);
		const ring = playback.rings()[0];
		expect(ring).toBeDefined();
		expect(ring.ring?.length).toBeLessThanOrEqual(24_000);
		expect(playback.sync.playing.peek()).toBe(false);
		const opening = ring.ring?.timestamp;
		for (let i = 0; i < 5; i++) expect(ring.read([new Float32Array(960), new Float32Array(960)])).toBe(0);
		await clock.advance(Duration.millis(500));
		expect(ring.ring?.timestamp).toBe(opening);
		video.set({ start: Duration.millis(20), end: Duration.millis(1020) });
		await clock.advance(Duration.ZERO);
		expect(ring.read([new Float32Array(960), new Float32Array(960)])).toBe(960);
		expect(ring.ring?.timestamp).toBe((opening ?? 0) + 20_000);
	} finally {
		remove.close();
		playback.close();
		installed.close();
	}
});

it("waits for video support before allowing audio-only startup", async () => {
	const playback = await play(Duration.millis(100), true);
	let resolve!: (supported: boolean) => void;
	using _decoder = stubSupport({
		video: () =>
			new Promise<boolean>((done) => {
				resolve = done;
			}),
	});
	const source = new VideoSource({
		broadcast: {
			out: {
				active: new Signal(undefined),
				catalog: new Signal({
					video: {
						renditions: {
							video: { codec: "vp8", codedWidth: 16, codedHeight: 16, container: { kind: "legacy" } },
						},
					},
				}),
			},
		} as unknown as Broadcast,
	});
	const video = new VideoDecoder({ source, sync: playback.sync });
	try {
		await waitFor(source.pending, (value) => Boolean(value));
		await playback.play(8);
		const ring = playback.rings()[0];
		expect(ring).toBeDefined();
		expect(ring.read([new Float32Array(960), new Float32Array(960)])).toBe(0);
		resolve(false);
		await waitFor(playback.sync.playing, (value) => Boolean(value));
		expect(ring.read([new Float32Array(960), new Float32Array(960)])).toBe(960);
	} finally {
		video.close();
		source.close();
		playback.close();
	}
});

for (const cmaf of [false, true]) {
	it(`a ${cmaf ? "CMAF" : "legacy"} hole re-primes the codec while keeping PCM and the clock`, async () => {
		const clock = new Manual();
		const installed = clock.install();
		const playback = await play(Duration.millis(100), true, cmaf);
		const reset = spyOn(playback.sync, "reset");
		const video = playback.sync.track({ target: new Signal<Duration | undefined>(undefined) });
		const prime = spyOn(AudioDecoder.prototype, "reset");
		try {
			await playback.play(7);
			expect(playback.sync.playing.peek()).toBe(true);
			const ring = playback.rings().at(-1);
			if (!ring) throw new Error("missing audio ring");
			ring.read([new Float32Array(960), new Float32Array(960)]);
			await playback.caughtUp();
			const held = ring.length;
			const reference = playback.sync.out.reference.peek();
			const resets = playback.resets();
			const parked = video.wait(Duration.millis(1000));
			expect(held).toBeGreaterThan(0);
			playback.push({ kind: "gap", timestamp: Duration.micros(160_000), duration: Duration.micros(20_000) });
			await waitFor(
				() => prime.mock.calls.length,
				(value) => value >= 1,
			);
			expect(prime).toHaveBeenCalledTimes(1);
			expect(reset).not.toHaveBeenCalled();
			expect(playback.resets()).toBe(resets);
			expect(ring.length).toBe(held);
			expect(playback.sync.out.reference.peek()).toBe(reference);
			expect(playback.sync.playing.peek()).toBe(true);
			expect(Bun.peek.status(parked)).toBe("pending");
			frameTimestamp = 160_000;
			await playback.play(1);
			expect(playback.sync.playing.peek()).toBe(true);
			expect(ring.read([new Float32Array(960), new Float32Array(960)])).toBe(960);
			await clock.advance(Duration.millis(1200));
			expect(await parked).toBe(true);
		} finally {
			playback.close();
			installed.close();
		}
	});
}

it.each([100, 1000])(
	"closing during shared startup at %dms releases the audio graph and backpressured reader",
	async (delay) => {
		const playback = await play(Duration.millis(delay), true);
		const video = new Signal<{ start: Duration; end: Duration } | null>(null);
		const remove = playback.sync.track({ target: new Signal(Duration.millis(delay)), startup: video });
		const disconnect = spyOn(FakeWorklet.prototype, "disconnect");
		const closeTrack = spyOn(Moq.Track.Subscriber.prototype, "close");
		try {
			await playback.play(delay / 20 + 30);
			expect(playback.sync.playing.peek()).toBe(false);
			const context = playback.context.peek() as unknown as FakeContext;
			expect(context).toBeDefined();
			const decoded = playback.inserted().length;
			playback.close();
			await waitFor(
				() => context.calls.close,
				(value) => value === 1,
			);
			expect(context.calls.close).toBe(1);
			expect(disconnect).toHaveBeenCalled();
			expect(closeTrack).toHaveBeenCalled();
			// The other track becoming ready cannot revive the cancelled audio reader.
			video.set({ start: Duration.millis(0), end: Duration.millis(delay) });
			// A ready video track should leave the closed audio reader unable to write.
			await yieldNow();
			expect(playback.inserted()).toHaveLength(decoded);
		} finally {
			remove.close();
			playback.close();
			disconnect.mockRestore();
			closeTrack.mockRestore();
		}
	},
);

it("a rejected audio support probe does not leave buffered video waiting on a pending track", async () => {
	const sync = new Sync({ delay: Duration.millis(100), lookahead: Duration.millis(1000) });
	const remove = sync.track({
		target: new Signal(Duration.millis(100)),
		startup: new Signal({ start: Duration.millis(0), end: Duration.millis(100) }),
	});
	let reject!: (error: Error) => void;
	audioSupport = () =>
		new Promise<boolean>((_resolve, fail) => {
			reject = fail;
		});
	const failure = new Error("audio support probe failed");
	const logged = spyOn(console, "warn").mockImplementation(() => {});
	const source = new Source({
		broadcast: {
			in: { enabled: new Signal(true), name: new Signal(Moq.Path.from("watched")) },
			out: {
				active: new Signal(undefined),
				catalog: new Signal({
					audio: {
						renditions: {
							audio: Catalog.AudioConfigSchema.parse({
								codec: "opus",
								container: { kind: "legacy" },
								sampleRate: 48000,
								numberOfChannels: 2,
							}),
						},
					},
				}),
			},
		} as unknown as Broadcast,
	});
	const decoder = new Decoder({ source, sync });
	try {
		await waitFor(source.pending, (value) => Boolean(value));
		remove.received(Duration.millis(0));
		// While the probe is pending, the other track should still be held at startup.
		await yieldNow();
		expect(sync.playing.peek()).toBe(false);
		reject(failure);
		await waitFor(sync.playing, (value) => Boolean(value));
		expect(source.out.available.peek()).toEqual({});
		expect(source.pending.peek()).toBe(false);
		expect(source.out.config.peek()).toBeUndefined();
		expect(sync.playing.peek()).toBe(true);
	} finally {
		decoder.close();
		source.close();
		remove.close();
		sync.close();
		logged.mockRestore();
	}
});

it.each([false, true])("releases shared startup across a hole in queued audio (CMAF=%s)", async (cmaf) => {
	const clock = new Manual();
	const installed = clock.install();
	const playback = await play(Duration.millis(1500), true, cmaf);
	const video = new Signal<{ start: Duration; end: Duration } | null>({
		start: Duration.millis(20),
		end: Duration.millis(1520),
	});
	const remove = playback.sync.track({ target: new Signal(Duration.millis(1500)), startup: video });
	try {
		await playback.play(25);
		// The audio after the hole counts, the hole itself does not.
		playback.queued([
			{ start: Duration.millis(520), end: Duration.millis(620) },
			{ start: Duration.millis(1500), end: Duration.millis(1600) },
		]);
		const next = frame();
		next.group = 1n;
		playback.push(next);
		await clock.advance(Duration.ZERO);
		const ring = playback.rings()[0];
		expect(ring.ring?.length).toBe(24000);
		expect(playback.sync.playing.peek()).toBe(false);
		expect(ring.read([new Float32Array(960), new Float32Array(960)])).toBe(0);
		// Enough arrives past the hole while it stays open.
		playback.queued([
			{ start: Duration.millis(520), end: Duration.millis(620) },
			{ start: Duration.millis(1500), end: Duration.millis(2500) },
		]);
		await clock.advance(Duration.ZERO);
		expect(playback.sync.playing.peek()).toBe(true);
		expect(ring.read([new Float32Array(960), new Float32Array(960)])).toBe(960);
	} finally {
		remove.close();
		playback.close();
		installed.close();
	}
});

// Audio may trail the clock by the stretch, or a buffered player's whole lookahead when that is longer,
// and a zero stretch turns the time stretch off in either mode. The subscription reaches the
// estimator's 2 s ceiling past the delay whatever the stretch is, while the ordered reader that
// delivers the audio waits a hole out for as long as the ring could still play it: the delay it holds
// plus that bound, never less than one stretch window.
for (const buffered of [false, true]) {
	it(`bounds ${buffered ? "buffered" : "live"} audio's lag by the stretch alone`, async () => {
		// The max delay each subscription last asked for, in the order they opened.
		const asked = new Map<Moq.Track.Subscriber, Duration | null | undefined>();
		const subscribe = Moq.Track.Consumer.prototype.subscribe;
		const update = Moq.Track.Subscriber.prototype.update;
		const subscribes = spyOn(Moq.Track.Consumer.prototype, "subscribe").mockImplementation(function (
			this: Moq.Track.Consumer,
			...args: Parameters<typeof subscribe>
		) {
			const subscriber = subscribe.apply(this, args);
			asked.set(subscriber, liveMax(args[0]));
			return subscriber;
		});
		const updates = spyOn(Moq.Track.Subscriber.prototype, "update").mockImplementation(function (
			this: Moq.Track.Subscriber,
			...args: Parameters<typeof update>
		) {
			asked.set(this, liveMax(args[0]));
			return update.apply(this, args);
		});
		const playback = await play(Duration.millis(100), buffered);
		try {
			await playback.play(12);
			const bound = () => worklets.at(-1)?.terms?.bound;
			expect(bound()).toBe(buffered ? 1000 : 200);
			const budgets = (hole: number) => [Duration.millis(2100), Duration.millis(hole)];
			expect([...asked.values()].slice(-2)).toEqual(budgets(buffered ? 1100 : 300));
			playback.stretch.set(Duration.millis(1500));
			await waitFor(bound, (value) => value === 1500);
			expect(bound()).toBe(1500);
			expect([...asked.values()].slice(-2)).toEqual(budgets(1600));
			playback.stretch.set(Duration.ZERO);
			await waitFor(bound, (value) => value === 0);
			expect(bound()).toBe(0);
			expect([...asked.values()].slice(-2)).toEqual(budgets(130));
		} finally {
			subscribes.mockRestore();
			updates.mockRestore();
			playback.close();
		}
	});
}

for (const cmaf of [false, true]) {
	for (const buffered of [false, true]) {
		it(`switches a running ${cmaf ? "CMAF" : "legacy"} player to ${buffered ? "buffered" : "live"} audio`, async () => {
			const playback = await play(Duration.millis(100), !buffered, cmaf);
			try {
				await playback.play(12);
				playback.lookahead.set(Duration.millis(buffered ? 1000 : 0));
				await waitFor(playback.sync.out.buffered, (value) => value === buffered);
				await playback.caughtUp();
				const inserted = playback.inserted().length;
				const start = frameTimestamp;
				for (const ms of [140, 120, 100, 80, 60, 40, 20, 0, 160]) {
					frameTimestamp = start + (ms - 20) * 1000;
					playback.push({ ...frame(), group: BigInt(1 + ms / 20) });
					await playback.caughtUp();
				}
				expect(playback.inserted().slice(inserted)).toEqual(
					(buffered ? [0, 20, 40, 60, 80] : [140, 160]).map((ms) => start + ms * 1000),
				);

				// Either ring keeps what it receives and plays onto the clock, which audio may trail by the
				// larger of the lookahead and the default stretch, even at a fixed delay.
				expect(worklets.at(-1)?.terms).toEqual({ latency: 100, bound: buffered ? 1000 : 200 });
			} finally {
				playback.close();
			}
		});
	}
}
