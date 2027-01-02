import { afterEach, beforeEach, describe, expect, it, mock, spyOn } from "bun:test";
import { readFileSync } from "node:fs";
import { Duration, type Installed, now, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import * as Catalog from "@moq/hang/catalog";
import * as Container from "@moq/hang/container";
import * as Moq from "@moq/net";
import { Effect, Signal } from "@moq/signals";
import { hooks } from "../../../net/src/internal.ts";
import type { Broadcast } from "../broadcast.ts";
import { defined } from "../defined.test-util.ts";
import { fakePlayer } from "../state.test-util.ts";
import { observeState } from "../state.ts";
import { DELAY_MAX, type Delay, STRETCH, Sync, Track } from "../sync.ts";
import { Timeline } from "../timeline.ts";
import { Decoder as VideoDecoder } from "../video/decoder.ts";
import { Source as VideoSource } from "../video/source.ts";
import { waitFor } from "../wait-for.test-util.ts";
import { FakeAudioData, stubGlobals, stubSupport } from "../webcodecs.test-util.ts";
import { AudioBuffer } from "./buffer.ts";
import { Decoder } from "./decoder.ts";
import type { Message, State, Terms } from "./render.ts";
import { AudioRingBuffer } from "./ring-buffer.ts";
import { Source } from "./source.ts";
import { Terminal } from "./terminal.ts";

let clock: Manual;
let installed: Installed;
beforeEach(() => {
	clock = new Manual();
	installed = clock.install();
});
afterEach(() => {
	installed.close();
});

// Every context built, and a gate the worklet module load waits on.
let contexts: FakeContext[] = [];
// The output latency each context built reports, in seconds.
let outputLatency = 0;
// Whether the browser lets a context start. A `resume()` before then stays pending, as Chrome's does.
let autoplay = true;
let moduleLoaded: Promise<void> = Promise.resolve();
// Thrown by the next worklet node built, as Web Audio does for a processor name nobody registered.
let workletThrows: Error | undefined;

class FakeContext extends EventTarget {
	state: AudioContextState = autoplay ? "running" : "suspended";
	currentTime = 0;
	readonly baseLatency = 0;
	readonly outputLatency = outputLatency;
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
		if (!autoplay) return new Promise<void>(() => {});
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
				else this.ring?.reset(msg.silent);
				this.#epoch = msg.epoch;
				this.#playing = msg.playing ?? true;
			} else if (msg.type === "playing" && msg.epoch === this.#epoch) this.#playing = msg.playing;
		},
		start() {},
	});
	constructor(context: FakeContext) {
		if (workletThrows) throw workletThrows;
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
			time: this.context.currentTime,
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

let decodedRate = 48_000;

function fakeAudioData(timestamp: number): FakeAudioData {
	const numberOfFrames = decodedRate / 50;
	return new FakeAudioData({
		format: "f32-planar",
		sampleRate: decodedRate,
		numberOfChannels: 2,
		numberOfFrames,
		timestamp,
		data: new Float32Array(numberOfFrames),
	});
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

let codecGlobals: Disposable;
let codecs = 0;
let codecErrors: AudioDecoderInit["error"][] = [];
// Thrown by the next `decode`, as WebCodecs does synchronously for a chunk it refuses.
let decodeThrows: Error | undefined;
// The same packet must fail again if replayed as pre-roll on a fresh codec.
const poison = new Uint8Array([1, 0xff]);
// Thrown by the next `configure`, as WebCodecs does for a config it cannot set up.
let configureThrows: Error | undefined;
let deferAudioOutput = false;
let pendingAudio: (() => void)[] = [];
let audioInputs: number[] = [];
// How many chunks every codec reads as holding, and where each `dequeue` is heard.
let codecQueue = 0;
let dequeues = new EventTarget();
let audioConfigs: AudioDecoderConfig[] = [];
let audioChunks: EncodedAudioChunkInit[] = [];
// The stub decoder's answer to the source's support probe.
let audioSupport: (config: AudioDecoderConfig) => Promise<boolean>;

beforeEach(() => {
	audioSupport = async () => true;
	frameTimestamp = 0;
	decodedRate = 48_000;
	codecs = 0;
	codecErrors = [];
	decodeThrows = undefined;
	configureThrows = undefined;
	deferAudioOutput = false;
	pendingAudio = [];
	audioInputs = [];
	codecQueue = 0;
	dequeues = new EventTarget();
	audioConfigs = [];
	audioChunks = [];
	contexts = [];
	outputLatency = 0;
	autoplay = true;
	worklets = [];
	moduleLoaded = Promise.resolve();
	workletThrows = undefined;
	class Codec {
		static async isConfigSupported(config: AudioDecoderConfig) {
			return { supported: await audioSupport(config), config };
		}
		state = "configured";
		needsKey = true;
		readonly init: AudioDecoderInit;
		addEventListener = dequeues.addEventListener.bind(dequeues);
		removeEventListener = dequeues.removeEventListener.bind(dequeues);
		get decodeQueueSize() {
			return codecQueue;
		}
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
		decode(chunk: EncodedAudioChunkInit) {
			if (decodeThrows) throw decodeThrows;
			if (chunk.data === poison) {
				queueMicrotask(() => this.init.error(new DOMException("corrupt packet", "EncodingError")));
				return;
			}
			if (this.needsKey && chunk.type !== "key") throw new DOMException("key chunk required", "DataError");
			this.needsKey = false;
			audioInputs.push(chunk.timestamp);
			const emit = () => this.init.output(fakeAudioData(chunk.timestamp) as unknown as AudioData);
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
		readonly data: EncodedAudioChunkInit["data"];
		constructor(init: EncodedAudioChunkInit) {
			this.data = init.data;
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
	codecGlobals = stubGlobals(values);
});

afterEach(() => {
	codecGlobals[Symbol.dispose]();
	mock.restore();
});

// Hands frames to whichever container consumer is reading, and ends a consumer's reads on close or
// once the publisher finishes the track. An Error stands in for a malformed read.
function feed() {
	let currentConsumer: Container.Consumer | undefined;
	const closed = new WeakSet<Container.Consumer>();
	const queue: (Read | Error)[] = [];
	const finished = new WeakMap<Container.Consumer, (Read | Error)[]>();
	let waiter:
		| { consumer: Container.Consumer; resolve: (read: Read | undefined) => void; reject: (err: Error) => void }
		| undefined;

	spyOn(Container.Consumer.prototype, "next").mockImplementation(function (this: Container.Consumer) {
		currentConsumer = this;
		if (closed.has(this)) return Promise.resolve(undefined);
		const read = (finished.get(this) ?? queue).shift();
		if (read instanceof Error) return Promise.reject(read);
		if (read || finished.has(this)) return Promise.resolve(read);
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

	// A read the stand-in hands over, past the live edge like any after the first.
	const place = (read: Read | undefined) => {
		if (!currentConsumer || !read || read.kind === "gap") return;
		const at = currentConsumer.place as Signal<Container.Place | undefined>;
		const group = at.peek()?.group ?? read.group;
		at.set({ group, settled: at.peek() !== undefined });
	};

	const push = (read: Read | Error) => {
		if (!(read instanceof Error)) place(read);
		const current = waiter;
		waiter = undefined;
		if (!current) queue.push(read);
		else if (read instanceof Error) current.reject(read);
		else current.resolve(read);
	};
	// Finish the track the current consumer reads.
	const finish = () => {
		if (currentConsumer) finished.set(currentConsumer, queue.splice(0));
		waiter?.resolve(undefined);
		waiter = undefined;
	};
	return {
		push,
		finish,
		reading: () => waiter !== undefined,
		// Network arrivals can advance while next() is held behind decoder backpressure.
		buffered: (ranges: Container.BufferedRanges) => {
			if (!currentConsumer) throw new Error("consumer has not started");
			(currentConsumer.buffered as Signal<Container.BufferedRanges>).set(ranges);
		},
	};
}

async function play(
	initial: Delay,
	buffered = false,
	cmaf = false,
	maxAge = Container.MAX_AGE,
	timeline?: Timeline,
	mode: "live" | "dvr" = "live",
) {
	// These cases test timeline handover after the optional decoder has loaded.
	if (cmaf) await import("@moq/hang/cmaf");
	const { push, finish, reading, buffered: queued } = feed();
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
	const publish = () => defined(producer.createTrack("audio", { timescale: Moq.Time.Timescale.MILLI, maxAge }));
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
		enabled,
		path: new Signal(Moq.Path.from("watched")),
		sync: new Signal(undefined),
		out: { catalog, active },
		relativeBroadcast,
		origin: new Signal(undefined),
		snapshot: new Signal(undefined),
	} as unknown as Broadcast);

	const delay = new Signal<Delay>(initial);
	const source = new Source({ broadcast });
	const lookahead = new Signal(Duration.millis(buffered ? 1000 : 0));
	const stretch = new Signal(STRETCH);
	const sync = new Sync({
		delay,
		lookahead,
		stretch,
		timeline,
		mode,
		clock: timeline && Catalog.ClockSchema.parse({ wall: 0 }),
	});
	// The decoder's own switch, which a mute or pause turns off.
	const decoding = new Signal(true);
	const decoder = new Decoder({ source, sync, enabled: decoding });
	await waitFor(reading, Boolean);
	if (!timeline && Duration.is(initial)) await waitFor(sync.out.delay, (value) => value.eq(initial));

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
		decoder,
		delay,
		lookahead,
		stretch,
		sync,
		push,
		caughtUp,
		reading,
		// Finish the track the decoder reads, still serving its cache, and publish a fresh one for the
		// next subscription.
		finish: () => {
			finish();
			track.finish();
			producer.removeTrack("audio");
			track = publish();
		},
		queued,
		enabled,
		decoding,
		context: decoder.out.context,
		stalled: () => decoder.out.stalled.peek(),
		blocked: () => decoder.out.blocked.peek(),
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

// Runtime codec failures get one replacement. A second failure before healthy PCM is fatal.
async function failAudioTwice(playback: Awaited<ReturnType<typeof play>>, failure: DOMException): Promise<void> {
	const count = playback.codecs();
	codecErrors.at(-1)?.(failure);
	await playback.play(1);
	await waitFor(playback.codecs, (value) => value === count + 1);
	codecErrors.at(-1)?.(failure);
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

it("flushes held audio when an unfinished track closes", async () => {
	const playback = await play(Duration.millis(100), true);
	try {
		await playback.play(1);
		expect(audioInputs).toHaveLength(0);
		const ring = worklets.at(-1);
		if (!ring?.ring) throw new Error("expected audio ring");
		ring.ring.read([new Float32Array(960), new Float32Array(960)]);
		await waitFor(playback.reading, Boolean);
		playback.push(new Moq.Errors.Dropped());
		await clock.advance(Duration.ZERO);
		await waitFor(playback.inserted, (value) => value.length > 0);
		expect(playback.error.peek()).toBeUndefined();
		expect(playback.inserted()).toHaveLength(1);
	} finally {
		playback.close();
	}
});

for (const cmaf of [false, true]) {
	it(`a ${cmaf ? "CMAF" : "legacy"} gap lands the codec outputs still pending before restarting it`, async () => {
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
		}
	});
}

it("flushes on an unmarked jump and preserves continuous variable-duration packets", async () => {
	const playback = await play(Duration.millis(100));
	const reset = spyOn(AudioDecoder.prototype, "reset");
	deferAudioOutput = true;
	try {
		for (const [at, duration] of [
			[20, 20],
			[60, 20],
			[80, 40],
			[120, 20],
		] as const) {
			const read = frame();
			read.frame.timestamp = Duration.millis(at);
			read.frame.duration = Duration.millis(duration);
			playback.push(read);
			await playback.caughtUp();
			expect(reset).toHaveBeenCalledTimes(at === 20 ? 0 : 1);
		}
		expect(playback.inserted()).toContain(20_000);
	} finally {
		playback.close();
	}
});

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

// What an app calls to interrupt playback, as the player does.
function interrupt(playback: Awaited<ReturnType<typeof play>>) {
	playback.sync.reset();
	playback.decoder.reset();
}

// The same frame sent again, as a later subscription receives what a relay still holds.
const copy = (read: Extract<Read, { kind: "frame" }>) => ({ ...read, frame: { ...read.frame, arrival: now() } });

describe("Decoder reset", () => {
	// Push `count` frames of a group past the track's first, whose encoder owes no warmup.
	const speak = async (playback: Awaited<ReturnType<typeof play>>, group: bigint, count: number) => {
		const sent = Array.from({ length: count }, () => ({ ...frame(), group }));
		for (const read of sent) {
			playback.push(read);
			await playback.caughtUp();
		}
		return sent.map(({ frame }) => frame.timestamp.asMicros());
	};

	// Hold the decode loop on one packet, returning how to let go of whatever held it.
	const parks: Record<string, (playback: Awaited<ReturnType<typeof play>>) => Promise<() => void>> = {
		"the codec's queue": async (playback) => {
			codecQueue = 1;
			playback.push(frame());
			await waitFor(playback.decoder.cause, (cause) => cause === "decoder");
			return () => {
				codecQueue = 0;
				dequeues.dispatchEvent(new Event("dequeue"));
			};
		},
		"a suspended context": async (playback) => {
			await playback.play(1);
			autoplay = false;
			await contexts[0].suspend();
			playback.push(frame());
			await yieldNow();
			expect(playback.reading()).toBe(false);
			return () => {
				autoplay = true;
				void contexts[0].resume();
			};
		},
		"a codec flush": async (playback) => {
			await playback.play(1);
			const flushed = Promise.withResolvers<void>();
			const flush = spyOn(AudioDecoder.prototype, "flush").mockImplementation(() => flushed.promise);
			frameTimestamp += 100_000;
			playback.push(frame());
			await waitFor(() => flush.mock.calls.length, Boolean);
			flush.mockRestore();
			return () => flushed.resolve();
		},
	};
	for (const [held, park] of Object.entries(parks)) {
		it(`drops a packet parked on ${held}`, async () => {
			const playback = await play(Duration.millis(100));
			try {
				const release = await park(playback);
				const before = audioInputs.length;
				interrupt(playback);
				await clock.advance(Duration.millis(1));
				// The loop reads on at once, though nothing let go of what held it.
				await waitFor(playback.reading, Boolean);
				expect(playback.decoder.cause.peek()).toBe("network");
				release();
				const fresh = await playback.play(3);
				expect(audioInputs.slice(before)).toEqual(fresh);
				expect(playback.error.peek()).toBeUndefined();
			} finally {
				codecQueue = 0;
				playback.close();
			}
		});
	}

	it("drops what the ring, the codec, the queue and the head hold", async () => {
		const playback = await play(Duration.millis(100), true);
		try {
			deferAudioOutput = true;
			// Three frames fall short of the head's 100 ms, so none reach the codec.
			await playback.play(3);
			interrupt(playback);
			await clock.advance(Duration.millis(1));
			expect(audioInputs).toEqual([]);

			// Enough to decode, its output still inside the codec as it is interrupted.
			await playback.play(6);
			expect(audioInputs.length).toBeGreaterThan(0);
			const stale = pendingAudio.splice(0);
			const queued = spyOn(AudioBuffer.prototype, "queued");
			// Behind a hole, so the consumer holds it past the reset.
			playback.queued([{ start: Duration.millis(900), end: Duration.secs(5) }]);
			interrupt(playback);
			for (const emit of stale) emit();
			await clock.advance(Duration.millis(1));
			expect(playback.inserted()).toEqual([]);
			expect(playback.buffered.peek()).toEqual([]);
			expect(queued.mock.lastCall).toEqual([undefined]);
			playback.queued([]);

			// A new head fills the delay before it plays.
			deferAudioOutput = false;
			const fresh = await playback.play(2);
			expect(playback.sync.playing.peek()).toBe(false);
			fresh.push(...(await playback.play(4)));
			await waitFor(playback.inserted, (at) => at.length > 0);
			expect(playback.inserted()).toEqual(fresh.slice(0, playback.inserted().length));
			expect(playback.sync.playing.peek()).toBe(true);
		} finally {
			playback.close();
		}
	});

	it("drops a distant utterance waiting for the tail before it to play", async () => {
		const playback = await play(Duration.millis(100), true);
		try {
			await playback.play(5);
			playback.push({ kind: "end", group: 0n, end: Duration.micros(frameTimestamp + 20_000) });
			await playback.caughtUp();
			frameTimestamp += 2_000_000;
			const distant = { ...frame(), group: 1n };
			const flush = spyOn(AudioDecoder.prototype, "flush");
			playback.push(distant);
			await waitFor(() => flush.mock.calls.length, Boolean);
			await yieldNow();
			interrupt(playback);
			await clock.advance(Duration.millis(1));
			await waitFor(playback.reading, Boolean);
			expect(audioInputs).not.toContain(distant.frame.timestamp.asMicros());
		} finally {
			playback.close();
		}
	});

	for (const gap of [false, true]) {
		it(`plays the opening whole after a reset${gap ? " and a gap" : ""}, and warms up after a later gap`, async () => {
			const playback = await play(Duration.millis(100));
			try {
				playback.restore({ warmup: 80 });
				await waitFor(playback.codecs, (value) => value >= 2);
				await speak(playback, 5n, 6);
				interrupt(playback);
				await clock.advance(Duration.millis(1));
				const lost: Read = { kind: "gap", timestamp: Duration.micros(frameTimestamp), duration: Duration.ZERO };
				if (gap) playback.push(lost);
				const before = playback.inserted().length;
				const chunks = audioChunks.length;
				const opening = await speak(playback, 6n, 3);
				// Nothing read ahead of it primes the codec, and none of it is trimmed for that.
				expect(audioChunks.slice(chunks).map(({ timestamp }) => timestamp)).toEqual(opening);
				expect(playback.inserted().slice(before)).toEqual(opening);

				// The 80 ms warmup has only three frames to replay, so it trims the fourth.
				playback.push(lost);
				frameTimestamp += 100_000;
				const [trimmed, next] = await speak(playback, 7n, 2);
				const primed = [60_000, 40_000, 20_000].map((ahead) => trimmed - ahead);
				expect(audioChunks.slice(chunks + 3).map(({ timestamp }) => timestamp)).toEqual([
					...primed,
					trimmed,
					next,
				]);
				expect(playback.inserted().slice(before)).toEqual([...opening, next]);
			} finally {
				playback.close();
			}
		});
	}

	it("keeps a join's warmup when nothing was received before the reset", async () => {
		const playback = await play(Duration.millis(100));
		try {
			playback.decoding.set(false);
			playback.restore({ warmup: 80 });
			await clock.advance(Duration.millis(1));
			playback.decoding.set(true);
			await waitFor(playback.codecs, (value) => value >= 2);
			interrupt(playback);
			await clock.advance(Duration.millis(1));
			const joined = await speak(playback, 5n, 6);
			expect(audioInputs).toEqual(joined);
			expect(playback.inserted()).toEqual(joined.slice(4));
		} finally {
			playback.close();
		}
	});

	it("suspends the graph when the rendition leaves during the silence", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play();
			interrupt(playback);
			worklets.at(-1)?.read([new Float32Array(128), new Float32Array(128)]);
			playback.remove();
			await clock.advance(Duration.millis(1));
			expect(contexts[0].state).toBe("suspended");
		} finally {
			playback.close();
		}
	});

	// Each leaves the attempt that was interrupted behind and subscribes to the same track anew.
	const resumes: Record<string, (playback: Awaited<ReturnType<typeof play>>) => Promise<void>> = {
		"an unmute": async (playback) => {
			playback.decoding.set(false);
			await clock.advance(Duration.millis(1));
			playback.decoding.set(true);
		},
		"a config change": async (playback) => playback.restore({ numberOfChannels: 1 }),
	};
	for (const [name, resume] of Object.entries(resumes)) {
		it(`plays none of the dropped frames again after ${name}`, async () => {
			const playback = await play(Duration.millis(100));
			try {
				const sent = [0n, 0n, 0n, 1n, 1n, 1n].map((group) => ({ ...frame(), group }));
				for (const read of sent) {
					playback.push(read);
					await playback.caughtUp();
				}
				interrupt(playback);
				const before = audioInputs.length;
				const subscriptions = playback.subscriptions();
				await clock.advance(Duration.millis(1));
				await resume(playback);
				await waitFor(() => playback.subscriptions() > subscriptions && playback.reading(), Boolean);
				await yieldNow();
				// The group that was being read continues, and its copy starts over.
				for (const read of sent) playback.push(copy(read));
				const fresh = [1n, 2n, 2n].map((group) => ({ ...frame(), group }));
				for (const read of fresh) {
					playback.push(read);
					await playback.caughtUp();
				}
				expect(audioInputs.slice(before)).toEqual(fresh.map(({ frame }) => frame.timestamp.asMicros()));
			} finally {
				playback.close();
			}
		});
	}

	for (const order of ["before", "after"] as const) {
		it(`counts frames received but never read as dropped by a reset ${order} a mute`, async () => {
			const playback = await play(Duration.millis(100), true);
			try {
				const sent = Array.from({ length: 40 }, () => frame());
				for (const read of sent) playback.push(read);
				playback.queued([{ start: sent[0].frame.timestamp, end: sent[39].frame.timestamp }]);
				await playback.caughtUp();
				expect(audioInputs.length).toBeLessThan(20);
				if (order === "before") interrupt(playback);
				playback.decoding.set(false);
				await clock.advance(Duration.millis(1));
				if (order === "after") interrupt(playback);
				await clock.advance(Duration.millis(1));
				const before = audioInputs.length;
				playback.decoding.set(true);
				await waitFor(playback.reading, Boolean);
				for (const read of sent) playback.push(copy(read));
				const fresh = await playback.play(6);
				expect(audioInputs.slice(before)).toEqual(fresh.slice(0, audioInputs.length - before));
				expect(audioInputs.length).toBeGreaterThan(before);
			} finally {
				playback.close();
			}
		});
	}

	it("plays another broadcast from its start, whatever the one before it dropped", async () => {
		const playback = await play(Duration.millis(100), true);
		const video = new Signal<{ start: Duration; end: Duration } | null>(null);
		const track = playback.sync.track({ target: new Signal(Duration.millis(100)), startup: video });
		try {
			await playback.play(8);
			interrupt(playback);
			playback.remove();
			await waitFor(playback.track, (value) => value === undefined);
			playback.replace();
			playback.restore();
			await waitFor(playback.track, (value) => value === "audio");
			await waitFor(playback.reading, Boolean);
			await clock.advance(Duration.millis(1));
			// Its opening holds video like any other.
			track.received(Duration.millis(20));
			video.set({ start: Duration.millis(20), end: Duration.millis(120) });
			await clock.advance(Duration.millis(1));
			expect(playback.sync.playing.peek()).toBe(false);
			const before = audioInputs.length;
			const fresh = await playback.play(6);
			await waitFor(playback.sync.playing, Boolean);
			expect(audioInputs.length).toBeGreaterThan(before);
			expect(audioInputs.slice(before)).toEqual(fresh.slice(0, audioInputs.length - before));
		} finally {
			track.close();
			playback.close();
		}
	});

	it("starts up another broadcast, though a reset comes before it plays", async () => {
		const playback = await play(Duration.millis(100), true);
		const render = async () => {
			worklets.at(-1)?.read([new Float32Array(128), new Float32Array(128)]);
			await clock.advance(Duration.millis(1));
		};
		try {
			await playback.play(8);
			await waitFor(playback.sync.playing, Boolean);
			await render();
			expect(playback.stalled()).toBe(false);
			interrupt(playback);
			await render();
			expect(playback.stalled()).toBe(false);
			playback.remove();
			await waitFor(playback.track, (value) => value === undefined);
			playback.replace();
			playback.restore();
			await waitFor(playback.track, (value) => value === "audio");
			await waitFor(playback.reading, Boolean);
			interrupt(playback);
			await render();
			expect(playback.stalled()).toBe(true);
		} finally {
			playback.close();
		}
	});

	it("holds buffered startup for audio only once a frame arrives after the reset", async () => {
		const playback = await play(Duration.millis(100), true);
		const video = new Signal<{ start: Duration; end: Duration } | null>(null);
		const track = playback.sync.track({ target: new Signal(Duration.millis(100)), startup: video });
		const ready = () => {
			track.received(Duration.millis(1_000));
			video.set({ start: Duration.millis(1_000), end: Duration.millis(1_100) });
		};
		try {
			await playback.play(8);
			interrupt(playback);
			await clock.advance(Duration.millis(1));
			ready();
			await clock.advance(Duration.millis(1));
			expect(playback.sync.playing.peek()).toBe(true);

			// A frame that did arrive is worth waiting for, as on any start.
			video.set(null);
			interrupt(playback);
			await clock.advance(Duration.millis(1));
			await playback.play(1);
			ready();
			await clock.advance(Duration.millis(1));
			expect(playback.sync.playing.peek()).toBe(false);
			await playback.play(6);
			await clock.advance(Duration.millis(1));
			expect(playback.sync.playing.peek()).toBe(true);
		} finally {
			track.close();
			playback.close();
		}
	});

	it("ends a finished track at once, its tail dropped", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play(8);
			playback.finish();
			await clock.advance(Duration.millis(1));
			expect(playback.ended()).toBe(false);
			playback.decoder.reset();
			await waitFor(playback.ended, Boolean);
			expect(playback.error.peek()).toBeUndefined();
		} finally {
			playback.close();
		}
	});

	it("reads on in history, dropping nothing it fetched", async () => {
		const playback = await play(Duration.millis(100), true, false, Container.MAX_AGE, undefined, "dvr");
		try {
			await playback.play(2);
			const fetched = frame();
			const before = audioInputs.length;
			interrupt(playback);
			playback.push(fetched);
			await playback.caughtUp();
			expect(audioInputs.slice(before)).toEqual([fetched.frame.timestamp.asMicros()]);
		} finally {
			playback.close();
		}
	});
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

// A head arriving newest-first, one group per frame, as a relay serving a live audience too sends it.
// Chrome's AudioDecoder stamps every output from its first input, so decoding the older frames after
// it shifts the rest of the track.
for (const cmaf of [false, true]) {
	it(`decodes a ${cmaf ? "CMAF" : "legacy"} buffered subscription head in timestamp order`, async () => {
		const playback = await play(Duration.millis(100), true, cmaf);
		try {
			for (const ms of [60, 40, 20, 0]) {
				frameTimestamp = (ms - 20) * 1000;
				playback.push({ ...frame(), group: BigInt(ms / 20) });
				await playback.caughtUp();
			}
			expect(playback.inserted()).toEqual([]);

			// Five 20 ms packets span the 100 ms floor, so the head plays from its oldest frame.
			frameTimestamp = 60_000;
			playback.push({ ...frame(), group: 4n });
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
				// OpusHead, version 1, stereo, a 520 ms pre-skip of 24,960 samples: past the 500 ms floor.
				playback.restore({ description: "4f707573486561640102" + "8061" + "80bb0000" + "0000" + "00" });
				await waitFor(
					() => audioConfigs.at(-1),
					(value) => value?.description !== undefined,
				);
				const target = playback.target().asMillis();
				const first = frameTimestamp + 20_000;
				while (frameTimestamp <= (target + 2000) * 1000) {
					playback.push(frame());
					// What arrives while the decode loop waits is still queued behind it, as a consumer reports.
					playback.queued([{ start: Duration.micros(first), end: Duration.micros(frameTimestamp + 20_000) }]);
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

// A reply written in one burst has its future-dated end as the live edge, so a buffered player
// joins the whole lookahead further back, where live playback joins at the delay. Fixed-delay mode
// opens only the delivery subscription (skipping the 2 s NetEQ observer); `"auto"` mode opens both.
for (const buffered of [false, true]) {
	it(`joins ${buffered ? "a buffered" : "live"} subscription within reach of ${buffered ? "delay + lookahead" : "the delay"}`, async () => {
		const joins: [Duration | null | undefined, Duration | null | undefined][] = [];
		const subscribe = Moq.Track.Consumer.prototype.subscribe;
		const subscribes = spyOn(Moq.Track.Consumer.prototype, "subscribe").mockImplementation(function (
			this: Moq.Track.Consumer,
			...args: Parameters<typeof subscribe>
		) {
			const start = args[0]?.ranges?.[0]?.start;
			joins.push(typeof start === "object" ? [start.live.min, start.live.max] : [undefined, undefined]);
			return subscribe.apply(this, args);
		});
		const playback = await play(Duration.millis(100), buffered);
		try {
			await playback.play();
			// The headroom to fetch it, and no min.
			expect(joins).toEqual([[null, Duration.millis(buffered ? 1600 : 600)]]);
			// Switching to `"auto"` opens the arrival-order observer subscription without restarting `read`.
			playback.delay.set("auto");
			await waitFor(
				() => joins.length,
				(n) => n === 2,
			);
			expect(joins).toHaveLength(2);
		} finally {
			subscribes.mockRestore();
			playback.close();
		}
	});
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
				// Joining, the headroom to fetch the delay replaces the wait for a hole.
				(value) => value?.eq(Duration.millis(100).add(Container.HEADROOM).add(DELAY_MAX)) === true,
			);
			await playback.play();
			expect(asked.at(-1)).toEqual(base);
			expect(trims.mock.calls.at(-1)?.[1]).toBe(DELAY_MAX.asMicros());
		} finally {
			trims.mockRestore();
			subscribes.mockRestore();
			updates.mockRestore();
			playback.close();
		}
	});

	it("keeps a fixed 100 ms total with audio and video floors above it", async () => {
		const playback = await play(Duration.millis(100));
		const video = playback.sync.track({ target: new Signal(Duration.millis(186)) });
		try {
			playback.restore({ jitter: 186, delay: 300 });
			await playback.play();
			expect(playback.target()).toEqual(Duration.millis(100));
			expect(playback.sync.out.maxDelay.peek()).toEqual(Duration.millis(100));
		} finally {
			video.close();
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

	it("resumes the same source when the fixed delay fits retention again", async () => {
		const playback = await play(Duration.millis(100), false, false, Duration.millis(500));
		try {
			playback.delay.set(Duration.millis(600));
			await waitFor(playback.error, Boolean);
			expect(playback.error.peek()).toBeInstanceOf(RangeError);
			expect(playback.codecs()).toBe(1);
			playback.delay.set(Duration.millis(100));
			await waitFor(playback.sync.out.delay, (value) => value.eq(Duration.millis(100)));
			await waitFor(playback.codecs, (value) => value === 2);
			expect(playback.error.peek()).toBeUndefined();
			await playback.play();
			expect(playback.codecs()).toBe(2);
		} finally {
			playback.close();
		}
	});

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
	it("plays the tail, suspends once drained, and resumes on return", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play(12);
			const [ring] = playback.rings();
			// The worklet reports the ring playing once it renders a quantum.
			expect(ring.read([new Float32Array(128), new Float32Array(128)])).toBe(128);
			expect(ring.stalled).toBe(false);

			playback.remove();
			await waitFor(playback.track, (value) => value === undefined);

			// The ring still holds the tail, so the graph keeps playing it.
			expect(contexts).toHaveLength(1);
			const [context] = contexts;
			expect(context.calls).toEqual({ suspend: 0, resume: 0, close: 0 });

			expect(drain(ring)).toBeGreaterThan(0);
			expect(playback.truncates()).toBe(0);
			expect(playback.resets()).toBe(0);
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
			playback.disable();
			await waitFor(playback.track, (value) => value === undefined);
			expect(playback.track()).toBeUndefined();

			playback.restore();
			await waitFor(playback.track, (value) => value === "audio");
			expect(playback.track()).toBe("audio");
			await playback.play(6);
			expect(playback.subscriptions()).toBe(2);
		} finally {
			playback.close();
		}
	});

	it("reports blocked audio only while it wants to play, until a gesture unlocks it", async () => {
		autoplay = false;
		const playback = await play(Duration.millis(100));
		try {
			await waitFor(playback.blocked, Boolean);
			// The ring is still stalled: only what the UI makes of it changes.
			expect(playback.stalled()).toBe(true);

			// A mute or pause, instant playout, and an absent rendition each want no sound.
			playback.decoding.set(false);
			await waitFor(playback.blocked, (blocked) => !blocked);
			playback.decoding.set(true);
			await waitFor(playback.blocked, Boolean);
			playback.delay.set("instant");
			await waitFor(playback.blocked, (blocked) => !blocked);
			playback.delay.set(Duration.millis(100));
			await waitFor(playback.blocked, Boolean);
			playback.remove();
			await waitFor(playback.blocked, (blocked) => !blocked);
			playback.restore();
			await waitFor(playback.blocked, Boolean);

			// A gesture the browser still refuses changes nothing.
			document.dispatchEvent(new Event("pointerdown"));
			await yieldNow();
			expect(playback.blocked()).toBe(true);

			autoplay = true;
			document.dispatchEvent(new Event("pointerup"));
			await waitFor(playback.blocked, (blocked) => !blocked);
			expect(contexts[0].state).toBe("running");
			// Running dry from here is a real stall.
			expect(playback.stalled()).toBe(true);
		} finally {
			playback.close();
		}
	});

	it("blames the codec only while a frame waits on it, and nothing before there is a graph", async () => {
		const module = Promise.withResolvers<void>();
		moduleLoaded = module.promise;
		const playback = await play(Duration.millis(100));
		const { cause } = playback.decoder;
		try {
			expect(playback.stalled()).toBe(true);
			expect(cause.peek()).toBeUndefined();
			module.resolve();
			await waitFor(cause, (value) => value === "network");

			codecQueue = 1;
			playback.push(frame());
			await waitFor(cause, (value) => value === "decoder");
			expect(audioInputs).toEqual([]);
			codecQueue = 0;
			dequeues.dispatchEvent(new Event("dequeue"));
			await waitFor(cause, (value) => value === "network");
			expect(audioInputs).toHaveLength(1);
		} finally {
			playback.close();
		}
	});

	it("does not report failed audio as blocked", async () => {
		autoplay = false;
		const playback = await play(Duration.millis(100));
		try {
			await waitFor(playback.blocked, Boolean);
			const failure = new DOMException("bad audio", "EncodingError");
			const count = playback.codecs();
			codecErrors.at(-1)?.(failure);
			playback.push(frame());
			await waitFor(playback.codecs, (value) => value === count + 1);
			codecErrors.at(-1)?.(failure);
			await waitFor(playback.error, Boolean);
			await waitFor(playback.blocked, (blocked) => !blocked);
			expect(contexts[0].state).toBe("suspended");
		} finally {
			playback.close();
		}
	});

	it("fills buffered startup while suspended and stops decoding until resume", async () => {
		const playback = await play(Duration.millis(100), true);
		try {
			const context = contexts[0];
			await context.suspend();
			for (let i = 0; i < 12; i++) playback.push(frame());
			await waitFor(playback.sync.playing, Boolean);
			const queued = audioInputs.length;
			expect(queued).toBeLessThan(12);
			await context.resume();
			await playOut(playback.rings()[0]);
			await waitFor(
				() => audioInputs.length,
				(count) => count === 12,
			);
		} finally {
			playback.close();
		}
	});

	for (const [name, lost, reset] of [
		["", false, false],
		[" after packet loss", true, false],
		[" though a reset left the ring silent", false, true],
	] as const) {
		it(`holds a distant utterance until the preceding PCM drains${name}`, async () => {
			const playback = await play(Duration.millis(100), true);
			try {
				await playback.play(5);
				const [ring] = playback.rings();
				if (reset) {
					ring.read([new Float32Array(128), new Float32Array(128)]);
					await yieldNow();
					interrupt(playback);
					await clock.advance(Duration.millis(1));
					expect(ring.ring?.silent).toBe(true);
					await playback.play(5);
				}
				const tail = ring.length;
				playback.push({
					kind: "end",
					group: 0n,
					end: Duration.micros(frameTimestamp + (lost ? 40_000 : 20_000)),
				});
				await playback.caughtUp();
				frameTimestamp += 2_000_000;
				const next = { ...frame(), group: 1n };
				const flush = spyOn(AudioDecoder.prototype, "flush");
				playback.push(next);
				await waitFor(() => flush.mock.calls.length, Boolean);
				await yieldNow();
				expect(playback.inserted()).not.toContain(next.frame.timestamp.asMicros());
				expect(ring.skips).toBe(0);
				expect(drain(ring)).toBe(tail);
				await waitFor(playback.inserted, (times) => times.includes(next.frame.timestamp.asMicros()));
			} finally {
				playback.close();
			}
		});
	}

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

	// The speaker runs ahead of the clock, so a cut in audio already written must be silence at once.
	it("runs dry into silence at a catalog end inside written audio", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play(12);
			const [ring] = playback.rings();
			playback.restore({ end: (frameTimestamp - 40_000) / 1000 });
			await yieldNow();
			drain(ring);
			await yieldNow();
			expect(ring.ring?.silent).toBe(true);
			expect(ring.ring?.underruns).toBe(0);
			expect(playback.stalled()).toBe(false);
		} finally {
			playback.close();
		}
	});

	// A barge-in can interrupt a turn before its first output, while the turn before it still plays.
	it("cuts a replacement at the catalog end declared before its first output", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play(12);
			const [ring] = playback.rings();
			drain(ring);

			const loc = { container: { kind: "loc" } };
			playback.restore(loc);
			await waitFor(playback.track, (value) => value === "audio");
			deferAudioOutput = true;
			const opened = frameTimestamp + 20_000;
			await playback.play(12);
			playback.restore({ ...loc, end: (opened + 40_000) / 1000 });
			await yieldNow();
			for (const emit of pendingAudio.splice(0)) emit();
			await yieldNow();
			// Two of the twelve frames come before the end.
			expect(drain(ring)).toBe((48_000 * 40) / 1000);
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
			}
		});
	}

	for (const [silent, buffered] of [
		["mute", false],
		["mute", true],
		["finish", false],
	] as const) {
		it(`retires the playing rendition when the selected one signals ${silent} without PCM${buffered ? " (buffered)" : ""}`, async () => {
			const playback = await play(Duration.millis(100), buffered);
			const close = spyOn(AudioDecoder.prototype, "close");
			try {
				await playback.play();
				const [ring] = playback.rings();
				const held = ring.length;
				playback.restore({ numberOfChannels: 1 });
				await waitFor(playback.codecs, (n) => n === 2);
				expect(close).not.toHaveBeenCalled();
				if (silent === "finish") playback.finish();
				else {
					// The end alone could mark where a rendition idled before resuming, so the
					// playing decoder runs until the clock passes what a resumed one could still play.
					const wait = spyOn(Track.prototype, "wait");
					for (let i = 0n; i < 3n; i++) {
						playback.push({ kind: "end", group: i, end: Duration.ZERO });
						await playback.caughtUp();
					}
					// However many ends a publisher sends, one wait covers them.
					expect(wait).toHaveBeenCalledTimes(1);
					expect(close).not.toHaveBeenCalled();
					// The delay and the stretch, however deep the lookahead.
					await clock.advance(Duration.millis(100).add(STRETCH));
				}
				await waitFor(playback.truncates, (n) => n === 1);
				// The playing decoder stops, but what it already decoded is still due.
				expect(close).toHaveBeenCalled();
				expect(ring.length).toBe(held);
				if (silent === "finish") await waitFor(playback.ended, Boolean);
				else expect(playback.ended()).toBe(false);
			} finally {
				playback.close();
			}
		});
	}

	it("keeps buffered audio when the replacement has only caught up with the speaker", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play();
			const [ring] = playback.rings();
			await clock.advance(Duration.millis(40));
			ring.context.currentTime = 0.04;
			ring.context.getOutputTimestamp = () => ({ contextTime: 0, performanceTime: 40 });
			const output = [new Float32Array(1920), new Float32Array(1920)];
			expect(ring.read(output)).toBe(1920);
			await yieldNow();
			expect(playback.timestamp()?.asMillis()).toBe(20);
			playback.restore({ numberOfChannels: 1 });
			await waitFor(playback.codecs, (n) => n === 2);
			// The output device already holds these packets. Neither can replace
			// what the worklet still has to play from 60 ms onward.
			frameTimestamp = 0;
			await playback.play(2);
			expect(playback.truncates()).toBe(0);
			expect(ring.length).toBe(3840);
			await playback.play(1);
			expect(playback.truncates()).toBe(1);
		} finally {
			playback.close();
		}
	});

	it("plays the first replacement packet when the declared tail has just drained", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play();
			const [ring] = playback.rings();
			playback.push({ kind: "end", group: 0n, end: Duration.micros(frameTimestamp + 20_000) });
			await playback.caughtUp();
			expect(drain(ring)).toBe(6 * 960);
			playback.restore({ numberOfChannels: 1 });
			await waitFor(playback.codecs, (n) => n === 2);
			await playback.play(1);
			expect(ring.read([new Float32Array(960), new Float32Array(960)])).toBe(960);
		} finally {
			playback.close();
		}
	});

	it("keeps rendering when a replacement overlaps the playhead of a declared tail", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play();
			const [ring] = playback.rings();
			playback.push({ kind: "end", group: 0n, end: Duration.micros(frameTimestamp + 20_000) });
			await playback.caughtUp();
			const output = [new Float32Array(960), new Float32Array(960)];
			expect(ring.read(output)).toBe(960);
			playback.restore({ numberOfChannels: 1 });
			await waitFor(playback.codecs, (n) => n === 2);
			// First replacement packet starts exactly where the worklet is rendering.
			frameTimestamp = 20_000;
			await playback.play(1);
			expect(playback.truncates()).toBe(1);
			expect(ring.read(output)).toBe(960);
		} finally {
			playback.close();
		}
	});

	it("decodes the outgoing audio held above the ring floor before switching", async () => {
		const playback = await play(Duration.millis(1000), true);
		try {
			const timestamps = await playback.play(50);
			playback.finish();
			await waitFor(playback.sync.playing, Boolean);
			const [ring] = playback.rings();
			await waitFor(() => ring.playing, Boolean);
			expect(playback.inserted().length).toBeLessThan(45);
			playback.restore({ numberOfChannels: 1 });
			await waitFor(playback.codecs, (n) => n === 2);
			// The replacement overlaps only the final 100 ms of the outgoing second.
			frameTimestamp = 900_000;
			await playback.play(55);
			await yieldNow();
			expect(playback.truncates()).toBe(0);
			await playOut(ring);
			expect(playback.truncates()).toBe(1);
			expect(playback.inserted().slice(0, 46)).toEqual(timestamps.slice(0, 46));
		} finally {
			playback.close();
		}
	});

	it("keeps playing through a layout change until the replacement emits PCM", async () => {
		const playback = await play(Duration.millis(100));
		const close = spyOn(AudioDecoder.prototype, "close");
		try {
			await playback.play();
			const [ring] = playback.rings();
			playback.restore({ numberOfChannels: 1 });
			await waitFor(playback.codecs, (value) => value === 2);
			expect(contexts).toHaveLength(1);
			expect(close).not.toHaveBeenCalled();
			expect(playback.truncates()).toBe(0);
			await playback.play(1);
			expect(close).toHaveBeenCalledTimes(1);
			expect(playback.truncates()).toBe(1);
			expect(playback.rings()).toEqual([ring]);
			expect(ring.length).toBe(7 * 960);
		} finally {
			playback.close();
		}
	});

	for (const [label, patch, rate] of [
		["channel-count", { numberOfChannels: 1 }, 48_000],
		["sample-rate", { sampleRate: 24_000 }, 24_000],
		["codec", { codec: "mp4a.40.2" }, 48_000],
	] as const) {
		// A joining subscription's group opens up to its join span behind live, so the replacement's
		// first frames land behind the outgoing tail, just ahead of the playhead.
		it(`keeps the outgoing tail when a ${label} switch opens behind it`, async () => {
			const playback = await play(Duration.millis(100));
			try {
				await playback.play(8);
				const [ring] = playback.rings();
				ring.read([new Float32Array(128), new Float32Array(128)]);
				const held = ring.length;
				decodedRate = rate;
				playback.restore(patch);
				await waitFor(playback.codecs, (value) => value === 2);
				frameTimestamp = 20_000;
				await playback.play(2);
				await waitFor(playback.truncates, (value) => value === 1);
				expect(playback.rings()).toEqual([ring]);
				expect(ring.length).toBe(held);
			} finally {
				playback.close();
			}
		});
	}

	// A publisher resuming a rendition nobody watched first marks where it idled, so a switch back reads
	// that stale end before the resumed audio. The outgoing decoder keeps feeding the ring until then.
	it("keeps decoding the outgoing audio when a switch back opens with a stale end", async () => {
		const playback = await play(Duration.millis(100));
		const close = spyOn(AudioDecoder.prototype, "close");
		try {
			await playback.play(8);
			const [ring] = playback.rings();
			ring.read([new Float32Array(128), new Float32Array(128)]);
			const held = ring.length;
			playback.restore({ numberOfChannels: 1 });
			await waitFor(playback.codecs, (value) => value === 2);
			playback.push({ kind: "end", group: 0n, end: Duration.ZERO });
			await playback.caughtUp();
			await clock.advance(Duration.millis(100));
			expect(close).not.toHaveBeenCalled();
			expect(playback.truncates()).toBe(0);

			// The resumed encoder's first group lands behind the outgoing tail.
			frameTimestamp = 20_000;
			for (let i = 0; i < 2; i++) {
				playback.push({ ...frame(), group: 1n });
				await playback.caughtUp();
			}
			expect(close).toHaveBeenCalledTimes(1);
			expect(playback.truncates()).toBe(1);
			expect(playback.rings()).toEqual([ring]);
			expect(ring.length).toBe(held);
			// Its end belonged to the utterance before, so the running ring was never flushed for it.
			await clock.advance(Duration.secs(2));
			expect(playback.truncates()).toBe(1);
			expect(playback.resets()).toBe(0);
			expect(ring.ring?.silent).toBe(false);
		} finally {
			playback.close();
		}
	});

	it("cancels a rapid switch back without retiring or truncating the active decoder", async () => {
		const playback = await play(Duration.millis(100));
		const close = spyOn(AudioDecoder.prototype, "close");
		try {
			await playback.play();
			playback.restore({ numberOfChannels: 1 });
			await waitFor(playback.codecs, (value) => value === 2);
			deferAudioOutput = true;
			await playback.play(1);
			playback.restore();
			await waitFor(
				() => close.mock.calls.length,
				(n) => n === 1,
			);
			for (const emit of pendingAudio.splice(0)) emit();
			expect(playback.truncates()).toBe(0);
			expect(playback.codecs()).toBe(2);
		} finally {
			playback.close();
		}
	});

	it("converts actual 24 kHz output onto the playing 48 kHz ring", async () => {
		const playback = await play(Duration.millis(100));
		try {
			await playback.play();
			const [ring] = playback.rings();
			playback.restore({ sampleRate: 24_000 });
			await waitFor(playback.codecs, (n) => n === 2);
			decodedRate = 24_000;
			await playback.play(2);
			expect(playback.rings()).toEqual([ring]);
			expect(playback.truncates()).toBe(1);
			// 160 ms less the converter's sub-millisecond lookahead.
			expect(ring.length).toBeGreaterThan(159 * 48);
			expect(ring.length).toBeLessThanOrEqual(160 * 48);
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

	it("keeps on-time groups eligible when the ring runs dry without stretch", async () => {
		const updates = spyOn(Moq.Track.Subscriber.prototype, "update");
		try {
			await stopAfterPlaying(async (playback) => {
				playback.stretch.set(Duration.ZERO);
				await waitFor(() => updates.mock.calls.some(([sub]) => liveMax(sub)?.asMillis() === 130), Boolean);
			});
			expect(liveMax(updates.mock.calls.at(-1)?.[0])?.asMillis()).toBeGreaterThanOrEqual(100);
		} finally {
			updates.mockRestore();
		}
	});

	it("counts a playing rendition that runs dry", async () => {
		expect(await stopAfterPlaying(async () => {})).toEqual({ stalls: 1, feedback: 1 });
	});

	it("counts nothing once the rendition leaves the catalog", async () => {
		expect(
			await stopAfterPlaying(async (playback) => {
				playback.remove();
				await waitFor(playback.track, (value) => value === undefined);
			}),
		).toEqual({ stalls: 0, feedback: 0 });
	});

	it("counts nothing once the rendition fails to decode", async () => {
		const counts = await stopAfterPlaying(async (playback) => {
			const failure = new DOMException("bad", "EncodingError");
			await failAudioTwice(playback, failure);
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
						await playback.play(2);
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
			await failAudioTwice(playback, failure);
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
			expect(playback.codecs()).toBe(2);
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
			await failAudioTwice(playback, failure);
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
			await failAudioTwice(playback, failure);
			await waitFor(playback.error, (value) => value === failure);
			playback.disable();
			await waitFor(playback.track, (value) => value === undefined);
			playback.restore();
			// Restoring the same rendition should leave its failure latched.
			await yieldNow();
			expect(playback.error.peek()).toBe(failure);
			expect(playback.codecs()).toBe(2);
		} finally {
			playback.close();
		}
	});
});

it("fails initial audio configuration without spending a runtime restart", async () => {
	const playback = await play(Duration.millis(100));
	try {
		configureThrows = new TypeError("invalid config");
		playback.restore({ numberOfChannels: 1 });
		await waitFor(playback.error, (value) => value === configureThrows);
		// One initial codec for each configuration.
		expect(playback.codecs()).toBe(2);
	} finally {
		playback.close();
	}
});

it("recovers a synchronous decode throw without replacing the subscription, clock or ring", async () => {
	const playback = await play(Duration.millis(100));
	const reset = spyOn(playback.sync, "reset");
	try {
		await playback.play();
		const subscriptions = playback.subscriptions();
		const [ring] = playback.rings();
		const resets = playback.resets();
		decodeThrows = new Error("decode refused");
		await playback.play(1);
		decodeThrows = undefined;
		const [next] = await playback.play(1);
		expect(playback.inserted().at(-1)).toBe(next);
		expect(playback.codecs()).toBe(2);
		expect(playback.subscriptions()).toBe(subscriptions);
		expect(playback.rings()).toEqual([ring]);
		expect(playback.resets()).toBe(resets);
		expect(reset).not.toHaveBeenCalled();
		expect(playback.error.peek()).toBeUndefined();
	} finally {
		playback.close();
	}
});

it("ignores retired audio callbacks and escalates a second failure after brief PCM", async () => {
	const playback = await play(Duration.millis(100));
	try {
		await playback.play();
		deferAudioOutput = true;
		await playback.play(1);
		const late = defined(pendingAudio.shift());
		const failure = new DOMException("bad packet", "EncodingError");
		codecErrors[0](failure);
		deferAudioOutput = false;
		const [next] = await playback.play(1);
		expect(playback.inserted().at(-1)).toBe(next);
		const decoded = playback.feedback().audio?.decoded;
		late();
		codecErrors[0](failure);
		await yieldNow();
		expect(playback.feedback().audio?.decoded).toBe(decoded);
		expect(playback.error.peek()).toBeUndefined();
		codecErrors[1](failure);
		await waitFor(playback.error, (value) => value === failure);
		expect(playback.codecs()).toBe(2);
		expect(playback.stats()?.errors).toBe(1);
	} finally {
		playback.close();
	}
});

it("reports a failed audio tail with no output when the publisher finishes", async () => {
	const playback = await play(Duration.millis(100));
	try {
		const failure = new DOMException("lost tail", "EncodingError");
		codecErrors[0](failure);
		playback.finish();
		await waitFor(playback.error, (value) => value === failure);
		expect(playback.codecs()).toBe(1);
	} finally {
		playback.close();
	}
});

it.each(["continuous", "stalled", "reprimed"])("requires sustained PCM for another restart (%s)", async (mode) => {
	const playback = await play(Duration.millis(100));
	try {
		await playback.play(8);
		const [ring] = playback.rings();
		const before = playback.codecs();
		codecErrors.at(-1)?.(new DOMException("first error", "EncodingError"));
		await playback.play(1);
		expect(playback.codecs()).toBe(before + 1);
		drain(ring);

		if (mode === "stalled") {
			await clock.advance(Duration.secs(5));
			frameTimestamp += 5_000_000;
			await playback.play(1);
		} else {
			// 250 packets of 20 ms each, in batches that fit the playout delay.
			for (let i = 0; i < 50; i++) {
				if (mode === "reprimed" && i === 25) {
					playback.push({ kind: "gap", timestamp: Duration.micros(frameTimestamp), duration: Duration.ZERO });
					await playback.caughtUp();
				}
				await clock.advance(Duration.millis(100));
				await playback.play(5);
				drain(ring);
			}
		}
		expect(playback.inserted().at(-1)).toBe(frameTimestamp);
		const second = new DOMException("second error", "EncodingError");
		codecErrors.at(-1)?.(second);
		await yieldNow();
		if (mode !== "continuous") {
			expect(playback.error.peek()).toBe(second);
			return;
		}
		const [next] = await playback.play(1);
		expect(playback.inserted().at(-1)).toBe(next);
		expect(playback.codecs()).toBe(before + 2);
		expect(playback.stats()?.errors).toBe(2);
		expect(playback.error.peek()).toBeUndefined();
	} finally {
		playback.close();
	}
});

it("wakes a parked audio decode when its codec fails", async () => {
	const playback = await play(Duration.millis(100));
	try {
		codecQueue = 1;
		playback.push(frame());
		await waitFor(playback.decoder.cause, (cause) => cause === "decoder");
		codecErrors[0](new DOMException("parked decoder error", "EncodingError"));
		// No dequeue event will arrive for the failed codec.
		await waitFor(playback.reading, Boolean);
		expect(playback.decoder.cause.peek()).toBe("network");
		codecQueue = 0;
		const [next] = await playback.play(1);
		expect(audioInputs).toEqual([next]);
		expect(playback.codecs()).toBe(2);
		expect(playback.error.peek()).toBeUndefined();
	} finally {
		codecQueue = 0;
		playback.close();
	}
});

it("does not replay a corrupt packet as warmup after an audio codec restart", async () => {
	const playback = await play(Duration.millis(100));
	try {
		playback.restore({ warmup: 80 });
		await waitFor(playback.codecs, (value) => value >= 2);
		await playback.play();
		const bad = frame();
		bad.frame.payload = poison;
		playback.push(bad);
		await playback.caughtUp();
		const before = audioChunks.length;
		const good = await playback.play(6);
		expect(audioChunks.slice(before).map((chunk) => chunk.timestamp)).toEqual(good);
		expect(playback.inserted().at(-1)).toBe(good.at(-1));
		expect(playback.codecs()).toBe(3);
		expect(playback.error.peek()).toBeUndefined();
	} finally {
		playback.close();
	}
});

it("does not build a worklet or start children when disabled as its module loads", async () => {
	const module = Promise.withResolvers<void>();
	moduleLoaded = module.promise;
	const playback = await play(Duration.millis(100));
	try {
		const context = defined(contexts.at(-1));
		// Firefox and Safari can still report a suspended context after close().
		context.close = async () => {
			context.calls.close++;
			context.state = "suspended";
		};
		const run = Effect.prototype.run;
		let staleChildren = 0;
		spyOn(Effect.prototype, "run").mockImplementation(function (this: Effect, fn) {
			if (this.abort.aborted) staleChildren++;
			return run.call(this, fn);
		});

		module.resolve();
		// Let addModule resume. Its enclosing promise settles just ahead of the disable rerun.
		await module.promise;
		playback.enabled.set(false);
		await yieldNow();

		expect(context.calls.close).toBe(1);
		expect({ nodes: worklets.length, staleChildren }).toEqual({ nodes: 0, staleChildren: 0 });
		expect(playback.timestamp()).toBeUndefined();
		expect(playback.stalled()).toBe(true);
	} finally {
		playback.close();
	}
});

// Loading the graph can fail on a CSP, a stale deploy, or the audio thread itself.
describe("an audio graph that fails to load", () => {
	const failure = new DOMException("worklet unavailable", "AbortError");
	// Each holds the graph loading until the returned function fails it.
	const faults = {
		"a rejected module": () => {
			const module = Promise.withResolvers<void>();
			moduleLoaded = module.promise;
			return () => module.reject(failure);
		},
		"a throwing node": () => {
			const module = Promise.withResolvers<void>();
			moduleLoaded = module.promise;
			workletThrows = failure;
			return () => module.resolve();
		},
	};

	for (const [fault, load] of Object.entries(faults)) {
		it(`reports ${fault} until the graph is rebuilt`, async () => {
			const fail = load();
			const close = spyOn(Moq.Track.Subscriber.prototype, "close");
			const playback = await play(Duration.millis(100));
			const signals = new Effect();
			try {
				const { decoder } = playback;
				const player = fakePlayer();
				player.video.source.out.catalog.set(undefined);
				player.video.source.out.config.set(undefined);
				const state = observeState(signals, { ...player, audio: decoder });
				await waitFor(state, ({ kind }) => kind === "buffering");
				expect(playback.stalled()).toBe(true);
				const closed = close.mock.calls.length;

				fail();
				await waitFor(playback.error, (value) => value === failure);
				await waitFor(playback.stallSignal, (value) => !value);
				await waitFor(state, ({ kind }) => kind === "failed");
				expect(state.peek()).toMatchObject({ source: "audio", message: "worklet unavailable" });
				expect(playback.codecs()).toBe(1);
				await waitFor(
					() => close.mock.calls.length,
					(count) => count > closed,
				);
				// A dead graph is no stall, and nothing is downloaded for it.
				expect(playback.stats()?.stalls ?? 0).toBe(0);
				expect(decoder.out.jitter?.peek()).toBeUndefined();

				moduleLoaded = Promise.resolve();
				workletThrows = undefined;
				playback.enabled.set(false);
				await waitFor(playback.error, (value) => value === undefined);
				await waitFor(playback.stallSignal, Boolean);
				playback.enabled.set(true);
				await waitFor(playback.reading, Boolean);
				const played = await playback.play();
				await waitFor(playback.inserted, (value) => value.length >= played.length);
				expect(playback.error.peek()).toBeUndefined();
				expect(playback.stats()?.stalls ?? 0).toBe(0);
			} finally {
				signals.close();
				playback.close();
				close.mockRestore();
			}
		});

		for (const mode of ["live", "dvr"] as const) {
			it(`releases ${mode === "dvr" ? "DVR" : "lookahead"} video from ${fault}`, async () => {
				const fail = load();
				const sync = new Sync({
					mode,
					delay: Duration.millis(100),
					lookahead: Duration.millis(mode === "dvr" ? 0 : 1000),
				});
				const video = sync.track({
					target: new Signal(Duration.millis(100)),
					startup: new Signal({ start: Duration.ZERO, end: Duration.millis(100) }),
				});
				const source = new Source({
					broadcast: {
						enabled: new Signal(true),
						path: new Signal(Moq.Path.from("watched")),
						sync: new Signal(undefined),
						out: {
							active: new Signal(undefined),
							catalog: new Signal({
								audio: {
									renditions: {
										audio: Catalog.AudioConfigSchema.parse({
											codec: "opus",
											container: { kind: "legacy" },
											sampleRate: 48_000,
											numberOfChannels: 2,
										}),
									},
								},
							}),
						},
						relativeBroadcast: () => undefined,
						origin: new Signal(undefined),
						snapshot: new Signal(undefined),
					} as unknown as Broadcast,
				});
				const decoder = new Decoder({ source, sync });
				try {
					await waitFor(source.out.config, Boolean);
					await waitFor(() => contexts.length, Boolean);
					video.received(Duration.ZERO);
					await clock.advance(Duration.secs(1));
					// Audio could still fill, so video waits for it.
					expect(sync.playing.peek()).toBe(false);

					fail();
					await waitFor(decoder.out.error, (value) => value === failure);
					await waitFor(sync.playing, Boolean);
				} finally {
					decoder.close();
					source.close();
					video.close();
					sync.close();
				}
			});
		}

		it(`ignores ${fault} once the graph is torn down`, async () => {
			const fail = load();
			const playback = await play(Duration.millis(100));
			try {
				playback.enabled.set(false);
				await waitFor(playback.context, (value) => value === undefined);
				fail();
				await yieldNow();
				expect(playback.error.peek()).toBeUndefined();
				expect(playback.stalled()).toBe(true);
			} finally {
				playback.close();
			}
		});
	}
});

// A manual clock installed at `ms`, so arrivals are stamped only as fast as a test advances it.
function manualAt(ms: number) {
	clock.jump(Duration.millis(ms));
	return { advance: (by: number) => clock.advance(Duration.millis(by)), installed: { close() {} } };
}

// A legacy container frame: the media timestamp, then one payload byte.
function legacyFrame(media: Duration): Moq.Group.Frame {
	const timestamp = Moq.Varint.encode(media.asMicros());
	const payload = new Uint8Array(timestamp.byteLength + 1);
	payload.set(timestamp, 0);
	payload[timestamp.byteLength] = 0x08; // One 20 ms Opus frame (RFC 6716, Table 1).
	return { payload, timestamp: Moq.Time.Timestamp.fromMicros(media.asMicros()) };
}

// A live "auto" playback reading real tracks through real container consumers on a manual clock.
// Groups of 20ms Opus frames, flushed in runs of `burst` frames, so each run's first frame lands that
// much late. Each tick renders 20ms from the decoder's ring the way the worklet does. `priority` is
// what the decoder subscribes with.
async function livePlayback(
	burst: number,
	{
		priority,
		initial = "auto",
		groupFrames = 1,
	}: { priority?: Signal<number>; initial?: Delay; groupFrames?: number } = {},
) {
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
		enabled: new Signal(true),
		path: new Signal(Moq.Path.from("watched")),
		sync: new Signal(undefined),
		out: { catalog, active: new Signal({ closed: {} }) },
		relativeBroadcast: (effect: Effect) => effect.get(media),
		origin: new Signal(undefined),
		snapshot: new Signal(undefined),
	} as unknown as Broadcast);
	const source = new Source({ broadcast });
	const delay = new Signal<Delay>(initial);
	const sync = new Sync({ delay });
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
	let group: Moq.Group.Producer | undefined;
	let held: number[] = [];
	let owed: Moq.Track.Requests | undefined;

	const ring = () => worklets.findLast((worklet) => worklet.ring && insert.mock.contexts.includes(worklet.ring));
	return {
		sync,
		delay,
		enabled,
		error: decoder.out.error,
		stats: decoder.out.stats,
		stalled: decoder.out.stalled,
		jitter: defined(decoder.out.jitter),
		// A muted preview observing the same arrivals through its own subscription.
		preview(path: Moq.Path.Valid) {
			enabled.set(false);
			const consumer = new Container.Consumer(track.subscribe({ ranges: [{}] }), {
				format: new Container.Legacy.Format("audio"),
				delay: { min: Duration.millis(33), max: Duration.millis(33) },
			});
			const video = sync.track({ target: new Signal(Duration.millis(33)), active: () => ({ path, consumer }) });
			const drain = async () => {
				for (;;) {
					const read = await consumer.next();
					if (!read) return;
					if (read.kind === "frame") video.received(read.frame.timestamp, read.frame.arrival);
				}
			};
			return { consumer, video, drained: drain() };
		},
		// Lose one whole group without changing the following media timestamps or arrival cadence.
		// An open fill nobody serves stands in for a session's feed, which owes the group until the
		// reader gives up on it.
		async hole() {
			if (held.length || group) throw new Error("a hole needs a group boundary and an empty delivery burst");
			owed ??= track.requests();
			sequence++;
			frame += groupFrames;
			await clock.advance(FRAME * groupFrames);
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
		// Publish every frame due through `until`, rendering 20ms per tick.
		async run(until: number) {
			for (let t = frame * FRAME; t <= until; t += FRAME) {
				await clock.advance(FRAME);
				for (; frame * FRAME <= t; frame++) {
					held.push(frame * FRAME);
					if (held.length < burst) continue;
					for (const timestamp of held) {
						group ??= hooks.createEmpty(track, sequence++);
						group.writeFrame(legacyFrame(Duration.millis(timestamp)));
						if ((timestamp / FRAME + 1) % groupFrames === 0) {
							group.finish();
							group = undefined;
						}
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

for (const same of [true, false]) {
	it(`first unmute ${same ? "inherits the preview estimate" : "starts cold on another media path"}`, async () => {
		outputLatency = 0.1;
		const playback = await livePlayback(1);
		const { consumer, video, drained } = playback.preview(same ? Moq.Path.empty() : Moq.Path.from("other"));
		try {
			await playback.run(20_000);
			const warm = consumer.spread.peek().asMillis();
			expect(warm).toBeLessThan(33);
			expect(playback.sync.out.delay.peek().asMillis()).toBe(33);
			playback.enabled.set(true);
			await playback.run(20_100);
			expect(playback.sync.out.delay.peek().asMillis()).toBe((same ? warm : 40) + 20 + 100);
		} finally {
			video.close();
			consumer.close();
			await drained;
			await playback.close();
		}
	});
}

it("exposes the measured arrival jitter while decoding", async () => {
	const smooth = await livePlayback(1);
	try {
		await smooth.run(20_000);
		const steady = smooth.jitter.peek();
		expect(steady?.asMillis()).toBeLessThan(33);

		smooth.enabled.set(false);
		await smooth.run(20_100);
		expect(smooth.jitter.peek()).toBeUndefined();
	} finally {
		await smooth.close();
	}

	// Flushed in runs of 12, so each run's first frame lands ~220ms late.
	const bursty = await livePlayback(12);
	try {
		expect(bursty.jitter.peek()).toBeUndefined();
		await bursty.run(20_000);
		expect(bursty.jitter.peek()?.asMillis()).toBeGreaterThan(200);
	} finally {
		await bursty.close();
	}
	// Closing mid-playback stops decoding, so no estimate remains.
	expect(bursty.jitter.peek()).toBeUndefined();
});

it("keeps measuring late audio in bounded automatic mode", async () => {
	const playback = await livePlayback(12, { initial: { max: Duration.millis(100) } });
	try {
		await playback.run(20_000);
		expect(playback.jitter.peek()?.asMillis()).toBeGreaterThan(200);
		expect(playback.sync.out.delay.peek().asMillis()).toBeLessThanOrEqual(100);
	} finally {
		await playback.close();
	}
});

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
	const playback = await livePlayback(1, { priority });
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

it("recovers from one live stall without resetting on adjacent 100 ms Opus groups", async () => {
	outputLatency = 0.03;
	const playback = await livePlayback(1, { groupFrames: 5 });
	const reset = spyOn(AudioDecoder.prototype, "reset");
	const flush = spyOn(AudioDecoder.prototype, "flush");
	try {
		await playback.run(19_980);
		expect(playback.stalled.peek()).toBe(false);
		const delay = playback.sync.out.delay.peek();
		// With 30 ms of device latency the starved reader waits just the delay
		// (held + 30 ms), less than the 80 ms span of a single group.
		expect(delay.asMillis()).toBeLessThan(80);
		// Hold two groups through a single underrun, then deliver both at once.
		playback.burst = 10;
		await playback.run(20_160);
		expect(playback.stalled.peek()).toBe(true);
		await playback.run(20_180);
		playback.burst = 1;
		await playback.run(22_980);
		expect(playback.stalled.peek()).toBe(false);
		expect(playback.stats.peek()?.stalls).toBe(1);
		expect(playback.sync.out.delay.peek()).toEqual(delay);
		expect(audioInputs.filter((t) => t >= 20_000_000 && t < 20_200_000)).toEqual(
			Array.from({ length: 10 }, (_, i) => 20_000_000 + i * 20_000),
		);
		expect(reset).not.toHaveBeenCalled();
		expect(flush).not.toHaveBeenCalled();
	} finally {
		await playback.close();
	}
});

it("a starved reader gives up a missing 100 ms Opus group at its shorter deadline", async () => {
	outputLatency = 0.03;
	const playback = await livePlayback(1, { initial: Duration.millis(70), groupFrames: 5 });
	const reset = spyOn(AudioDecoder.prototype, "reset");
	try {
		await playback.run(980);
		expect(playback.stalled.peek()).toBe(false);
		await playback.hole();
		// The successor lands at 1100. Its first 60 ms drain the ring. A starved
		// reader waits 40 ms held + 30 ms from arrival, even if the successor stops.
		await playback.run(1160);
		expect(playback.stalled.peek()).toBe(true);
		await clock.advance(Duration.millis(9));
		expect(reset).not.toHaveBeenCalled();
		await clock.advance(Duration.millis(1));
		expect(reset).toHaveBeenCalledTimes(1);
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

	it("keeps the learned spread after a stretch at a fixed delay and one late burst", async () => {
		const playback = await livePlayback(1);
		try {
			await playback.run(10_000);
			const warm = playback.sync.out.delay.peek();
			const ring = playback.ring();
			playback.delay.set(Duration.millis(100));
			// Long enough that counting the stretch as silence would raise the estimate.
			await playback.run(30_000);
			expect(playback.sync.out.delay.peek()).toEqual(Duration.millis(100));
			playback.delay.set("auto");
			await playback.run(32_000);
			expect(playback.sync.out.delay.peek()).toEqual(warm);
			expect(playback.ring()).toBe(ring);

			playback.burst = 40;
			await playback.run(32_800);
			playback.burst = 1;
			await playback.run(35_000);
			expect(playback.sync.out.delay.peek()).toEqual(warm);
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
			await playback.run(10_000);
			const warm = playback.sync.out.delay.peek();

			playback.enabled.set(false);
			await playback.run(11_000);
			playback.enabled.set(true);
			// Past the join, so the outage below is measured as the path's.
			await playback.run(13_000);

			// One outage: 800ms of frames held back and flushed at once.
			playback.burst = 40;
			await playback.run(13_800);
			playback.burst = 1;
			await playback.run(16_000);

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

	it("stops holding the delay once the rendition is removed", async () => {
		const playback = await livePlayback(12);
		try {
			await playback.run(20_000);
			const warm = playback.sync.out.delay.peek();
			expect(warm.asMillis()).toBeGreaterThan(200);

			playback.remove();
			await waitFor(playback.sync.out.delay, (value) => value.lt(warm));

			expect(playback.sync.out.delay.peek().lt(warm)).toBe(true);
		} finally {
			await playback.close();
		}
	});
});

it("keeps audio's opening buffered while an enabled video track fills", async () => {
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
	}
});

it("releases buffered video when audio exhausts recovery before startup", async () => {
	const playback = await play(Duration.millis(100), true);
	const video = playback.sync.track({
		target: new Signal(Duration.millis(100)),
		startup: new Signal({ start: Duration.ZERO, end: Duration.millis(100) }),
	});
	try {
		video.received(Duration.ZERO);
		await clock.advance(Duration.ZERO);
		expect(playback.sync.playing.peek()).toBe(false);
		const failure = new DOMException("bad audio", "EncodingError");
		codecErrors[0](failure);
		await playback.play(6);
		await waitFor(playback.codecs, (count) => count === 2);
		codecErrors[1](failure);
		await waitFor(playback.error, (error) => error === failure);
		await waitFor(playback.sync.playing, Boolean);
	} finally {
		video.close();
		playback.close();
	}
});

it("starts above the decoded audio floor without expanding PCM storage", async () => {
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
			path: new Signal(Moq.Path.from("live")),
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
			origin: new Signal(undefined),
			snapshot: new Signal(undefined),
		} as unknown as Broadcast,
	});
	const video = new VideoDecoder({ source, sync: playback.sync });
	try {
		await waitFor(source.pending, (value) => Boolean(value));
		await playback.play(8);
		const ring = playback.rings()[0];
		expect(ring).toBeDefined();
		expect(ring.read([new Float32Array(960), new Float32Array(960)])).toBe(0);
		await clock.advance(Duration.millis(201));
		expect(playback.sync.playing.peek()).toBe(false);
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
			enabled: new Signal(true),
			path: new Signal(Moq.Path.from("watched")),
			sync: new Signal(undefined),
			out: {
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
			origin: new Signal(undefined),
			snapshot: new Signal(undefined),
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
		// The ordered read reports the hole once it gives up on it, which releases the held head.
		playback.push({ kind: "gap", timestamp: Duration.millis(620), duration: Duration.millis(880) });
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
	}
});

it("keeps the ordered audio subscription steady as the group delay moves within one budget step", async () => {
	const delay = new Signal(Duration.millis(140));
	const timeline = new Timeline({ delay });
	const subscribe = spyOn(Moq.Track.Consumer.prototype, "subscribe");
	const playback = await play("auto", false, false, Container.MAX_AGE, timeline);
	try {
		await playback.play(12);
		// The group uses a fixed delay, so the local auto mode opens no observer.
		expect(subscribe).toHaveBeenCalledTimes(1);
		const reader = subscribe.mock.results[0].value;
		if (!(reader instanceof Moq.Track.Subscriber)) throw new Error("no audio subscription");
		const asked = () => liveMax(reader.subscription.peek());
		const budget = playback.sync.out.budget.peek();
		expect(budget).toEqual(Duration.millis(150));
		expect(asked()).toEqual(budget.add(STRETCH));
		delay.set(Duration.millis(130));
		await waitFor(playback.sync.out.delay, (value) => value.eq(delay.peek()));
		await yieldNow();
		expect(asked()).toEqual(budget.add(STRETCH));
	} finally {
		subscribe.mockRestore();
		playback.close();
		timeline.close();
	}
});

// The coarse bound a group member asks upstream for moves with the group, but the ring's terms don't
// depend on it: a change of it alone sends the ring no new latency, which would restart its smoothing.
it("sends the ring no new latency when only the upstream bound moves", async () => {
	const playback = await play(Duration.millis(100));
	try {
		await playback.play(12);
		const worklet = worklets.at(-1);
		if (!worklet) throw new Error("no worklet");
		const post = worklet.port.postMessage;
		let latencies = 0;
		worklet.port.postMessage = (msg: Message) => {
			if (msg.type === "latency") latencies++;
			post(msg);
		};
		(playback.sync.out.budget as Signal<Duration>).set(Duration.millis(1500));
		await yieldNow();
		expect(latencies).toBe(0);
	} finally {
		playback.close();
		await yieldNow();
	}
});

// Audio may trail the clock by the stretch, or a buffered player's whole lookahead when that is longer,
// and a zero stretch turns the time stretch off in either mode. Fixed-delay mode runs only the ordered
// delivery subscription (no 2 s NetEQ observer), and the device consumes part of the fixed delay.
for (const [buffered, latency] of [
	[false, 0],
	[true, 0],
	[false, 40],
	[true, 40],
] as const) {
	it(`bounds ${buffered ? "buffered" : "live"} audio's lag by the stretch alone at ${latency} ms output latency`, async () => {
		outputLatency = latency / 1000;
		const held = 100 - latency;
		const join = 1100;
		const hole = (wait: number) => (buffered ? Math.max(held + wait, join) : held + wait);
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
			// Fixed-delay mode skips the 2 s NetEQ observer, opening only the ordered delivery subscription.
			expect([...asked.values()]).toEqual([Duration.millis(hole(200))]);
			playback.stretch.set(Duration.millis(1500));
			await waitFor(bound, (value) => value === 1500);
			expect(bound()).toBe(1500);
			expect([...asked.values()]).toEqual([Duration.millis(hole(1500))]);
			playback.stretch.set(Duration.ZERO);
			await waitFor(bound, (value) => value === 0);
			expect(bound()).toBe(0);
			expect([...asked.values()]).toEqual([Duration.millis(hole(30))]);
		} finally {
			subscribes.mockRestore();
			updates.mockRestore();
			playback.close();
		}
	});
}

for (const initial of ["auto", {}, { min: Duration.millis(100), max: Duration.millis(500) }] as const) {
	it(`opens the late-arrival observer for ${initial === "auto" ? "auto" : "bounded auto"} delay`, async () => {
		const subscribe = Moq.Track.Consumer.prototype.subscribe;
		const subscribes = spyOn(Moq.Track.Consumer.prototype, "subscribe").mockImplementation(function (
			this: Moq.Track.Consumer,
			...args: Parameters<typeof subscribe>
		) {
			return subscribe.apply(this, args);
		});
		const playback = await play(initial);
		try {
			await playback.play(12);
			// The ordered reader and the wider observer are both live in automatic modes.
			expect(subscribes).toHaveBeenCalledTimes(2);
		} finally {
			subscribes.mockRestore();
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
				// A newest-first head: buffered audio holds it until it spans the floor and plays it sorted,
				// where live audio skips what is older than its live edge.
				const head = buffered ? [80, 60, 40, 20, 0, 100] : [140, 120, 100, 80, 60, 40, 20, 0, 160];
				for (const ms of head) {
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
