import { afterEach, beforeEach, expect, mock, spyOn, test } from "bun:test";
import { Duration, type Installed, wall, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import * as Moq from "@moq/net";
import { Effect, Signal } from "@moq/signals";
import * as MediaClock from "../media-clock.ts";
import { FakeAudioData, FakeEncodedAudioChunk, samplesOf } from "./webcodecs.test-util.ts";

let clock: Manual;
let installed: Installed;
beforeEach(() => {
	clock = new Manual();
	installed = clock.install();
});
afterEach(() => {
	installed.close();
});

// The capture pulls its processor in as a `?worklet` blob URL, which the bun test loader can't
// resolve. Stub it so the module imports; the value is only ever passed to our fake addModule.
mock.module("./capture-worklet.ts?worklet", () => ({ default: async () => "blob:fake-capture" }));

const { Capture } = await import("./capture.ts");
const { Encoder } = await import("./encoder.ts");

const flush = () => new Promise<void>((resolve) => queueMicrotask(resolve));
async function settle(times = 5): Promise<void> {
	for (let i = 0; i < times; i++) await flush();
}

// Models the WebAudio surface the audio Capture touches. The key detail is `AudioContext.close()`: on
// Firefox and Safari it does NOT synchronously flip `.state` to "closed" (it stays "suspended"), which
// is exactly the browser behavior the old `context.state === "closed"` guard failed to account for.
function installFakeWebAudio(userAgent = "Mozilla/5.0 (X11; Linux x86_64)") {
	// Never resolves during the test, so the spawned worklet load stays pending until teardown.
	const addModule = () => new Promise<void>(() => {});
	let audioWorkletNodes = 0;
	const requested: (AudioContextOptions & { sinkId?: unknown })[] = [];

	// Already running, as after a gesture, so only the pending module load holds the worklet back.
	class FakeAudioContext extends EventTarget {
		state: AudioContextState = "running";
		audioWorklet = { addModule };
		constructor(options?: AudioContextOptions) {
			super();
			requested.push(options ?? {});
		}
		resume(): Promise<void> {
			return Promise.resolve();
		}
		close(): Promise<void> {
			// Firefox/Safari behavior: never flips to "closed" synchronously.
			return Promise.resolve();
		}
	}

	class FakeMediaStream {}

	class FakeGraphNode {
		channelCount = 2;
		connect(): void {}
		disconnect(): void {}
	}

	class FakeAudioWorkletNode {
		constructor(_context: unknown, _name: string) {
			audioWorkletNodes++;
			// The real constructor throws when the module registration was abandoned mid-load.
			throw new DOMException("Unknown AudioWorklet name 'capture'", "InvalidStateError");
		}
	}

	const globals: Record<string, unknown> = {
		navigator: { userAgent },
		document: new EventTarget(),
		AudioContext: FakeAudioContext,
		MediaStream: FakeMediaStream,
		MediaStreamAudioSourceNode: FakeGraphNode,
		GainNode: FakeGraphNode,
		AudioWorkletNode: FakeAudioWorkletNode,
	};

	const originals = new Map<string, PropertyDescriptor | undefined>();
	for (const [name, value] of Object.entries(globals)) {
		originals.set(name, Object.getOwnPropertyDescriptor(globalThis, name));
		Object.defineProperty(globalThis, name, { configurable: true, writable: true, value });
	}

	return {
		get audioWorkletNodes() {
			return audioWorkletNodes;
		},
		get requested() {
			return requested;
		},
		[Symbol.dispose]() {
			for (const [name, original] of originals) {
				if (original) Object.defineProperty(globalThis, name, original);
				else Reflect.deleteProperty(globalThis, name);
			}
		},
	};
}

function fakeSource(sampleRate: number | undefined = 48_000) {
	return {
		kind: "audio",
		getSettings: () => ({ deviceId: "", groupId: "", sampleRate }),
		getConstraints: () => ({}),
	};
}

// Regression: when the current run of Capture's track path is torn down while `audioWorklet.addModule` is still
// pending, no AudioWorkletNode may be constructed for that abandoned run. The old guard keyed off
// `context.state === "closed"`, which is never true on Firefox/Safari, so it fell through and threw.
test("does not construct an AudioWorkletNode when torn down mid worklet load", async () => {
	using webaudio = installFakeWebAudio();
	const error = spyOn(console, "error").mockImplementation(() => {});

	const capture = new Capture({
		enabled: true,
		source: new Signal(fakeSource()) as never,
	});

	// Let the capture spawn its task and park it on the pending addModule race.
	await settle();

	// Tear the run down before the module finishes loading. cleanup() calls context.close(), which on
	// Firefox/Safari leaves .state === "suspended", then the teardown wins the race.
	capture.close();
	await settle();

	expect(webaudio.audioWorkletNodes).toBe(0);
	expect(error).not.toHaveBeenCalled();
});

// Regression: a Bluetooth mic on macOS reports 44100 after an A2DP flip. Capturing at that rate means
// the encoder silently resamples to 48000 while the catalog advertises 44100, which no Opus decoder can
// honor: Safari's AudioDecoder fails every decode with InternalAudioDecoderCocoa.
async function requestedRate(sampleRate: number | undefined, override?: number) {
	using webaudio = installFakeWebAudio();

	const capture = new Capture({
		enabled: true,
		source: new Signal(fakeSource(sampleRate)) as never,
		...(override !== undefined ? { sampleRate: override } : {}),
	});
	await settle();
	capture.close();
	await settle();

	return webaudio.requested.at(-1)?.sampleRate;
}

test("snaps a rate Opus can't decode up to full band", async () => {
	expect(await requestedRate(44_100)).toBe(48_000);
	expect(await requestedRate(22_050)).toBe(48_000);
});

// Every rate Opus takes is also in the AAC table, so a narrowband mic is left alone rather than
// upsampled: a voice track has nothing above 8kHz to recover.
test("leaves a rate both codecs support alone", async () => {
	expect(await requestedRate(16_000)).toBe(16_000);
	expect(await requestedRate(48_000)).toBe(48_000);
});

// captureStream() tracks report no rate, which would otherwise let the AudioContext fall back to the
// machine's output rate (44100 on most Macs).
test("requests full band when the source reports no rate", async () => {
	expect(await requestedRate(undefined)).toBe(48_000);
});

test("honors an explicit rate override", async () => {
	expect(await requestedRate(48_000, 16_000)).toBe(16_000);
});

// A device's render callback can be 43 ms long, which bursts the frames handed to the encoder. The
// capture graph is never audible, so it renders to no device, which Chromium paces every 10 ms, but
// only where that keeps real time: on macOS it runs at a quarter speed.
for (const [platform, userAgent, sinkId] of [
	["Windows", "Mozilla/5.0 (Windows NT 10.0; Win64; x64)", { type: "none" }],
	["Linux", "Mozilla/5.0 (X11; Linux x86_64)", { type: "none" }],
	["macOS", "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)", undefined],
	["Android", "Mozilla/5.0 (Linux; Android 10; K)", undefined],
] as const) {
	test(`picks the capture graph's output device on ${platform}`, async () => {
		using webaudio = installFakeWebAudio(userAgent);

		const capture = new Capture({
			enabled: true,
			source: new Signal(fakeSource()) as never,
		});
		await settle();
		capture.close();
		await settle();

		expect(webaudio.requested.at(-1)?.sinkId).toEqual(sinkId);
	});
}

// Regression: tweaking an encoder knob must not tear down the microphone. The capture used to take
// the codec as an input, so it rebuilt the AudioContext on a codec change, dropping the worklet and
// closing the track being published. Now the capture is codec-independent, which it has to be:
// several renditions share one, and they can encode differently.
test("never rebuilds the capture graph for encoder settings", async () => {
	using webaudio = installFakeWebAudio();

	const rate = new Signal<number | undefined>(undefined);
	const capture = new Capture({
		enabled: true,
		source: new Signal(fakeSource()) as never,
		sampleRate: rate,
	});
	await settle();
	expect(webaudio.requested.length).toBe(1);

	// Only something that changes the capture itself may rebuild it.
	rate.set(16_000);
	await settle();
	expect(webaudio.requested.length).toBe(2);

	capture.close();
	await settle();
});

// The gap this fanout closes: a decoded file exposes one ReadableStream, so the second rendition
// used to throw on a locked stream and publish nothing while still advertising a catalog.
test("feeds every rendition off one decoded source", async () => {
	let push!: (value: number) => void;
	const samples = new ReadableStream<AudioData>({
		start(controller) {
			push = (value) =>
				controller.enqueue(
					new FakeAudioData({
						format: "f32-planar",
						sampleRate: 48_000,
						numberOfChannels: 1,
						numberOfFrames: 4,
						timestamp: value * 1000,
						data: new Float32Array(4).fill(value),
					}),
				);
		},
	});

	const capture = new Capture({
		enabled: true,
		source: new Signal({ samples, sampleRate: 48_000, channelCount: 1 }) as never,
	});
	await settle();

	const fanout = capture.out.frames.peek();
	expect(fanout).toBeDefined();

	// Both renditions attach before anything is published; a late one only sees what comes next.
	const first = new Effect();
	const second = new Effect();
	const a = fanout?.subscribe(first).getReader();
	const b = fanout?.subscribe(second).getReader();

	for (const value of [1, 2, 3]) {
		push(value);

		// Both renditions see the same audio; neither steals it from the other.
		expect((await a?.read())?.value?.channels[0][0]).toBe(value);
		expect((await b?.read())?.value?.channels[0][0]).toBe(value);
	}

	first.close();
	second.close();
	capture.close();
	await settle();
});

// Models a browser that gates audio on a gesture: a context built without user activation starts
// suspended, renders nothing, and `resume()` never settles until the page has been interacted with.
function installGatedWebAudio(addModule: () => Promise<void> = () => Promise.resolve()) {
	const page = new EventTarget();
	let activated = false;
	const contexts: GatedContext[] = [];
	const worklets: GatedWorklet[] = [];
	const roots: FakeGraphNode[] = [];

	class GatedContext extends EventTarget {
		state: string = "suspended";
		sampleRate: number;
		audioWorklet = { addModule };
		constructor(options?: AudioContextOptions) {
			super();
			this.sampleRate = options?.sampleRate ?? 48_000;
			contexts.push(this);
		}
		resume(): Promise<void> {
			// Safari holds an interrupted context until the interruption ends, whatever the page does.
			if (!activated || this.state === "interrupted") return new Promise(() => {});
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

	class GatedWorklet {
		port = Object.assign(new EventTarget(), { start: () => {} });
		constructor() {
			worklets.push(this);
		}
		connect(): void {}
		disconnect(): void {}
		// What the processor posts once the graph renders a quantum, by default now.
		render(rendered = wall().asUnixMillis(), samples = 128, value = 0): void {
			const data = { channels: [new Float32Array(samples).fill(value)], rendered };
			this.port.dispatchEvent(new MessageEvent("message", { data }));
		}
	}

	class FakeGraphNode {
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
			// As browsers do: there is no such edge to remove.
			else if (!this.outputs.delete(node)) throw new DOMException("not connected", "InvalidAccessError");
		}
	}

	const globals: Record<string, unknown> = {
		document: page,
		AudioContext: GatedContext,
		MediaStream: class {},
		MediaStreamAudioSourceNode: FakeGraphNode,
		AudioWorkletNode: GatedWorklet,
		navigator: {
			userAgent: "",
			userActivation: {
				get hasBeenActive() {
					return activated;
				},
			},
		},
	};

	const originals = new Map<string, PropertyDescriptor | undefined>();
	for (const [name, value] of Object.entries(globals)) {
		originals.set(name, Object.getOwnPropertyDescriptor(globalThis, name));
		Object.defineProperty(globalThis, name, { configurable: true, writable: true, value });
	}

	return {
		contexts,
		worklets,
		roots,
		// A real click: the page gains user activation, then the event reaches its listeners.
		gesture() {
			activated = true;
			page.dispatchEvent(new Event("pointerdown"));
		},
		[Symbol.dispose]() {
			for (const [name, original] of originals) {
				if (original) Object.defineProperty(globalThis, name, original);
				else Reflect.deleteProperty(globalThis, name);
			}
		},
	};
}

// Regression: a source handed over before any gesture (a pre-granted microphone on page load) built a
// context that stayed suspended forever, since nothing ever resumed it. The worklet never posted, so the
// format and with it the audio catalog never appeared, even after the user clicked.
test("captures once a gesture resumes a context built before one", async () => {
	// On a manual clock, so no host pause between reads can move the stamp.
	try {
		using webaudio = installGatedWebAudio();

		const capture = new Capture({ enabled: true, source: new Signal(fakeSource()) as never });
		await settle();

		// Suspended: no worklet stamping frames against a clock that isn't moving, and no format.
		expect(webaudio.contexts[0].state).toBe("suspended");
		expect(webaudio.worklets.length).toBe(0);
		expect(capture.out.format.peek()).toBeUndefined();
		// Blocked, so `<moq-publish>` doesn't hold its announce for audio that may never come.
		expect(capture.blocked.peek()).toBe("gesture");

		// The page waits a while for the click.
		clock.jump(Duration.millis(5_000));
		webaudio.gesture();
		await settle();

		expect(webaudio.contexts[0].state).toBe("running");
		expect(capture.blocked.peek()).toBeUndefined();
		expect(webaudio.worklets.length).toBe(1);

		const effect = new Effect();
		const reader = capture.out.frames.peek()?.subscribe(effect).getReader();
		const rendered = MediaClock.now().asMicros();
		webaudio.worklets[0].render();
		expect(capture.out.format.peek()).toEqual({ sampleRate: 48_000, channelCount: 1 });

		// Audio is stamped when it was rendered, not when the source appeared, so it stays on the same
		// media clock as video however long the page waited for the click. The first sample was captured
		// a quantum before the render.
		const quantum = (128 / 48_000) * 1_000_000;
		expect((await reader?.read())?.value?.timestamp.asMicros()).toBeCloseTo(rendered - quantum, 3);
		effect.close();

		capture.close();
		await settle();
	} finally {
	}
});

// Regression: the root's blanket disconnect ran before the worklet's own edge was removed, so removing
// that edge threw InvalidAccessError and every microphone turn-off logged a cleanup error.
test("tears a running capture down without errors", async () => {
	using webaudio = installGatedWebAudio();
	const error = spyOn(console, "error").mockImplementation(() => {});

	try {
		webaudio.gesture();
		const capture = new Capture({ enabled: true, source: new Signal(fakeSource()) as never });
		await settle();
		expect([...webaudio.roots[0].outputs]).toEqual([webaudio.worklets[0]]);

		capture.close();
		await settle();

		expect(webaudio.roots[0].outputs.size).toBe(0);
		expect(error).not.toHaveBeenCalled();
	} finally {
		error.mockRestore();
	}
});

test("a rate swap keeps delivering until the first replacement quantum, and a layout change reuses the graph", async () => {
	using webaudio = installGatedWebAudio();
	webaudio.gesture();
	const capture = new Capture({ source: fakeSource() as never });
	const scope = new Effect();
	try {
		await settle();
		const frames = capture.out.frames.peek();
		const reader = frames?.subscribe(scope).getReader();
		webaudio.worklets[0].render(undefined, 128, 1);
		await reader?.read();
		capture.sampleRate.set(24_000);
		await settle();
		expect(capture.out.format.peek()?.sampleRate).toBe(48_000);
		expect(capture.out.frames.peek()).toBe(frames);
		webaudio.worklets[0].render(undefined, 128, 1);
		const last = (await reader?.read())?.value;
		if (!last) throw new Error("lost outgoing quantum");
		// A fresh MediaStreamAudioSource can render zero-filled quanta before it receives input.
		webaudio.worklets[1].render();
		expect(capture.out.format.peek()?.sampleRate).toBe(48_000);
		webaudio.worklets[1].render(undefined, 128, 1);
		const first = (await reader?.read())?.value;
		expect(first?.timestamp.asMicros()).toBeCloseTo(
			last.timestamp.asMicros() + (last.channels[0].length * 1e6) / 48_000,
			3,
		);
		expect(capture.out.format.peek()?.sampleRate).toBe(24_000);
		expect(webaudio.roots[0].outputs.size).toBe(0);
		capture.channelCount.set(2);
		await settle();
		expect(webaudio.contexts).toHaveLength(2);
		expect(webaudio.worklets).toHaveLength(2);
	} finally {
		scope.close();
		capture.close();
	}
});

// A suspended graph carries nothing, so an interrupted context (Safari, on a phone call) must not
// leave the format behind for the encoder to keep advertising.
test("drops the format while the context is interrupted", async () => {
	using webaudio = installGatedWebAudio();

	const capture = new Capture({ enabled: true, source: new Signal(fakeSource()) as never });
	await settle();
	webaudio.gesture();
	await settle();
	webaudio.worklets[0].render();
	expect(capture.out.format.peek()).toBeDefined();

	webaudio.contexts[0].transition("interrupted");
	await settle();
	expect(capture.out.format.peek()).toBeUndefined();
	// The page was activated, so the context is expected back without another gesture.
	expect(capture.blocked.peek()).toBeUndefined();
	expect(capture.out.frames.peek()).toBeUndefined();
	// The retired worklet is cut from the source, or it keeps posting alongside its replacement.
	expect(webaudio.roots[0].outputs.size).toBe(0);

	// Back to running rebuilds the worklet on a fresh anchor.
	webaudio.contexts[0].transition("running");
	await settle();
	expect(webaudio.worklets.length).toBe(2);
	expect([...webaudio.roots[0].outputs]).toEqual([webaudio.worklets[1]]);
	webaudio.worklets[1].render();
	expect(capture.out.format.peek()).toBeDefined();

	capture.close();
	await settle();
});

// Regression: a worklet that failed to load left the capture unblocked on an activated page, so
// `<moq-publish>` waited forever on audio that could never arrive, and every other rendition with it.
test("blocks when the worklet fails to load", async () => {
	using webaudio = installGatedWebAudio(() => Promise.reject(new Error("addModule failed")));
	const error = spyOn(console, "error").mockImplementation(() => {});

	webaudio.gesture();
	const capture = new Capture({ enabled: true, source: new Signal(fakeSource()) as never });
	await settle();

	expect(webaudio.contexts[0].state).toBe("running");
	expect(capture.blocked.peek()).toBe("failed");
	expect(capture.out.format.peek()).toBeUndefined();

	capture.close();
	await settle();
	error.mockRestore();
});

test("a worklet that fails before the first gesture reports the failure, which no gesture fixes", async () => {
	using webaudio = installGatedWebAudio(() => Promise.reject(new Error("addModule failed")));
	const error = spyOn(console, "error").mockImplementation(() => {});

	const capture = new Capture({ enabled: true, source: new Signal(fakeSource()) as never });
	await settle();

	expect(webaudio.contexts[0].state).toBe("suspended");
	expect(capture.blocked.peek()).toBe("failed");

	capture.close();
	await settle();
	error.mockRestore();
});

// Any graph construction that throws blocks the same way, e.g. a channel count the node refuses.
test("blocks when the worklet node can't be built, until its inputs change", async () => {
	using webaudio = installGatedWebAudio();
	const error = spyOn(console, "error").mockImplementation(() => {});
	const Working = globalThis.AudioWorkletNode;
	Object.defineProperty(globalThis, "AudioWorkletNode", {
		configurable: true,
		writable: true,
		value: class {
			constructor() {
				throw new Error("NotSupportedError");
			}
		},
	});

	webaudio.gesture();
	const capture = new Capture({ enabled: true, source: new Signal(fakeSource()) as never, channelCount: 64 });
	while (!capture.blocked.peek()) await capture.blocked.changed();
	expect(webaudio.contexts[0].state).toBe("running");
	expect(capture.blocked.peek()).toBe("failed");

	// A new channel count rebuilds the graph, so the failure no longer stands.
	Object.defineProperty(globalThis, "AudioWorkletNode", { configurable: true, writable: true, value: Working });
	capture.channelCount.set(1);
	await settle();
	expect(capture.blocked.peek()).toBeUndefined();
	expect(webaudio.worklets.length).toBe(1);

	capture.close();
	await settle();
	error.mockRestore();
});

// An AudioEncoder that counts its instances, so a test can fail one and see whether another is built.
function installFailableAudioEncoder() {
	const instances: { fail(error: Error): void }[] = [];

	class FailableAudioEncoder {
		state: CodecState = "unconfigured";
		#output: AudioEncoderInit["output"];
		#error: AudioEncoderInit["error"];
		constructor(init: AudioEncoderInit) {
			this.#output = init.output;
			this.#error = init.error;
			instances.push(this);
		}
		configure(): void {
			this.state = "configured";
		}
		// The input passes through unencoded with no priming, so the priming probe measures none.
		encode(data: AudioData): void {
			this.#output(new FakeEncodedAudioChunk({ timestamp: data.timestamp, samples: samplesOf(data) }));
		}
		async flush(): Promise<void> {
			// The throwaway priming probe is not a live capture encoder.
			instances.splice(instances.indexOf(this), 1);
		}
		close(): void {
			this.state = "closed";
		}
		fail(error: Error): void {
			this.state = "closed";
			this.#error(error as DOMException);
		}
	}

	class FakeAudioDecoder {
		state: CodecState = "unconfigured";
		#output: AudioDecoderInit["output"];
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

	// The decoder has to exist, or the encoder loads the Opus polyfill instead.
	const globals: Record<string, unknown> = {
		AudioEncoder: FailableAudioEncoder,
		AudioDecoder: FakeAudioDecoder,
		AudioData: FakeAudioData,
	};
	const originals = new Map<string, PropertyDescriptor | undefined>();
	for (const [name, value] of Object.entries(globals)) {
		originals.set(name, Object.getOwnPropertyDescriptor(globalThis, name));
		Object.defineProperty(globalThis, name, { configurable: true, writable: true, value });
	}

	return {
		instances,
		[Symbol.dispose]() {
			for (const [name, original] of originals) {
				if (original) Object.defineProperty(globalThis, name, original);
				else Reflect.deleteProperty(globalThis, name);
			}
		},
	};
}

// `<moq-publish>` hands the capture and its encoder one `enabled`, so a mute drops the capture's
// format. A failed encoder re-arms only for a different source, such as the new track a re-enabled
// microphone opens, never for the same source coming back from a mute or an interrupted context.
test("a failed encoder stays failed until the capture source changes", async () => {
	using webaudio = installGatedWebAudio();
	using codecs = installFailableAudioEncoder();
	const error = spyOn(console, "error").mockImplementation(() => {});

	webaudio.gesture();
	const enabled = new Signal(true);
	const source = new Signal(fakeSource());
	const capture = new Capture({ enabled, source: source as never });
	const track = new Moq.Track.Producer("audio", { timescale: Moq.Time.Timescale.MILLI });
	const rendition = {
		slot: new Signal(undefined),
		config: new Signal(undefined),
		stats: new Signal(undefined),
		track: new Signal<Moq.Track.Producer | undefined>(track),
		join: new Signal(undefined),
		close: () => {},
	};
	const encoder = new Encoder("audio", {
		broadcast: {
			audio: () => rendition,
			in: { maxAge: new Signal(undefined), onDemand: new Signal("off") },
		} as never,
		capture,
		enabled,
	});
	// Renders a quantum on the newest graph, which is when the capture reports its format.
	const render = async () => {
		await settle();
		webaudio.worklets.at(-1)?.render();
		await settle();
	};

	try {
		await render();
		if (!encoder.out.catalog.peek()) await encoder.out.catalog.changed();
		expect(codecs.instances).toHaveLength(1);
		const failure = new Error("audio encoder failed");
		codecs.instances[0].fail(failure);
		await settle();
		expect(encoder.out.error.peek()).toBe(failure);

		// A mute keeps the failure visible, and the unmute hands back the same source and format.
		enabled.set(false);
		await settle();
		expect(capture.out.format.peek()).toBeUndefined();
		expect(encoder.out.error.peek()).toBe(failure);
		enabled.set(true);
		await render();
		expect(capture.out.format.peek()).toBeDefined();
		expect(encoder.out.error.peek()).toBe(failure);

		// So does a context Safari interrupts and gives back.
		webaudio.contexts.at(-1)?.transition("interrupted");
		await settle();
		expect(capture.out.format.peek()).toBeUndefined();
		webaudio.contexts.at(-1)?.transition("running");
		await render();
		expect(capture.out.format.peek()).toBeDefined();
		expect(encoder.out.error.peek()).toBe(failure);
		expect(codecs.instances).toHaveLength(1);

		// A new source retries once.
		source.set(fakeSource());
		await render();
		expect(encoder.out.error.peek()).toBeUndefined();
		expect(codecs.instances).toHaveLength(2);
	} finally {
		encoder.close();
		capture.close();
		track.finish();
		track.close();
		await settle();
		error.mockRestore();
	}
});

// A host sleep stops the worklet's sample count while the media clock jumps the gap, so each quantum
// takes the jump too, or audio would land behind video by the sleep and expire from the encoder's
// backlog as it arrives.
test("microphone audio takes the media clock's suspend jumps", async () => {
	// On a manual clock, so the sleep is the only time that passes between the reads.
	using webaudio = installGatedWebAudio();
	webaudio.gesture();
	const capture = new Capture({ enabled: true, source: new Signal(fakeSource()) as never });
	const effect = new Effect();
	try {
		await settle();
		const frames = capture.out.frames.peek()?.subscribe(effect);
		if (!frames) throw new Error("no capture frames");
		const reader = frames.getReader();
		const worklet = webaudio.worklets[0];

		worklet.render();
		const first = await reader.read();
		const before = first.value?.timestamp.asMicros() ?? 0;
		// The resampler holds the last sample back to interpolate toward.
		const stamped = ((first.value?.channels[0].length ?? 0) / 48_000) * 1_000_000;

		// An hour asleep: the wall clock moved on while the monotonic clock and the sample count stood.
		const asleep = Duration.secs(3600);
		const slept = wall().asUnixMillis();
		clock.suspend(asleep);
		// Rendered before the sleep but delivered after it: captured before the jump, so it continues
		// the timeline rather than taking the jump.
		worklet.render(slept);
		const flight = (await reader.read()).value;
		expect(flight?.timestamp.asMicros()).toBeCloseTo(before + stamped, 0);
		const flown = ((flight?.channels[0].length ?? 0) / 48_000) * 1_000_000;
		worklet.render();
		const after = (await reader.read()).value?.timestamp.asMicros() ?? 0;
		expect(after).toBeCloseTo(before + stamped + flown + asleep.asMicros(), 0);
		expect(Math.abs(after - MediaClock.now().asMicros())).toBeLessThan(1_000_000);
	} finally {
		effect.close();
		capture.close();
		await settle();
		// The suspend left the media timeline an hour ahead, and the next Manual clock has the same
		// origin, so it would continue it: a read on the host clock's own origin starts a new one.
		MediaClock.now();
	}
});

// A page stalled for seconds delivers every quantum the audio thread rendered meanwhile at once. Each
// carries when it was rendered, so the backlog keeps its timeline: neither re-anchored as time no
// sample covers, nor dropped as audio that ran ahead.
test("a stalled page keeps the microphone's timeline", async () => {
	using webaudio = installGatedWebAudio();
	webaudio.gesture();
	const capture = new Capture({ enabled: true, source: new Signal(fakeSource()) as never });
	const effect = new Effect();
	try {
		await settle();
		const reader = capture.out.frames.peek()?.subscribe(effect).getReader();
		if (!reader) throw new Error("no capture frames");
		const worklet = webaudio.worklets[0];
		const quantum = Duration.millis(10);
		const frames: { start: number; end: number }[] = [];
		const render = async (rendered?: number) => {
			worklet.render(rendered, 480);
			const frame = (await reader.read()).value;
			if (!frame) throw new Error("no frame");
			const start = frame.timestamp.asMicros();
			frames.push({ start, end: start + (frame.channels[0].length / 48_000) * 1_000_000 });
		};

		// Ten seconds on time, five rendered while the page stalls, then ten more on time.
		for (let i = 0; i < 1_000; i++) {
			await render();
			clock.jump(quantum);
		}
		const stalled = wall().asUnixMillis();
		clock.jump(Duration.millis(5_000));
		for (let i = 0; i < 500; i++) await render(stalled + i * 10);
		for (let i = 0; i < 1_000; i++) {
			await render();
			clock.jump(quantum);
		}

		expect(frames.length).toBe(2_500);
		const gaps = frames.slice(1).filter((frame, i) => Math.abs(frame.start - frames[i].end) > 1);
		expect(gaps).toEqual([]);
	} finally {
		effect.close();
		capture.close();
		await settle();
	}
});

// A page still stalled for five seconds after a four second sleep: the backlog it then delivers was
// rendered from the moment the host woke, so the timeline takes the jump on the first quantum
// rendered after the sleep, not on whichever reaches the page first.
test("a page stalled past a suspend takes the jump where the audio thread woke", async () => {
	using webaudio = installGatedWebAudio();
	webaudio.gesture();
	const capture = new Capture({ enabled: true, source: new Signal(fakeSource()) as never });
	const effect = new Effect();
	try {
		await settle();
		const quantum = Duration.millis(10);
		const reader = capture.out.frames.peek()?.subscribe(effect).getReader();
		if (!reader) throw new Error("no capture frames");
		const worklet = webaudio.worklets[0];
		const frames: { start: number; end: number }[] = [];
		const render = async (rendered?: number) => {
			worklet.render(rendered, 480);
			const frame = (await reader.read()).value;
			if (!frame) throw new Error("no frame");
			const start = frame.timestamp.asMicros();
			frames.push({ start, end: start + (frame.channels[0].length / 48_000) * 1_000_000 });
		};

		for (let i = 0; i < 1_000; i++) {
			await render();
			clock.jump(quantum);
		}
		// One quantum rendered just before the sleep, then five seconds of rendering after it before the
		// page catches up.
		const asleep = wall().asUnixMillis();
		clock.suspend(Duration.secs(4));
		const awake = wall().asUnixMillis();
		clock.jump(Duration.secs(5));
		await render(asleep);
		for (let i = 0; i < 500; i++) await render(awake + i * 10);
		for (let i = 0; i < 1_000; i++) {
			await render();
			clock.jump(quantum);
		}

		expect(frames.length).toBe(2_501);
		const gaps = frames
			.slice(1)
			.map((frame, i) => ({ at: i + 1, gap: frame.start - frames[i].end }))
			.filter(({ gap }) => Math.abs(gap) > 1);
		// The one gap is the sleep, after the quantum in flight across it.
		expect(gaps.map(({ at }) => at)).toEqual([1_001]);
		expect(Math.abs(gaps[0].gap - 4_000_000)).toBeLessThan(20_000);
	} finally {
		effect.close();
		capture.close();
		await settle();
		// The suspend left the media timeline an hour ahead, and the next Manual clock has the same
		// origin, so it would continue it: a read on the host clock's own origin starts a new one.
		MediaClock.now();
	}
});

// Chromium's track processor, handing over the blocks a test pushes.
function installTrackProcessor() {
	const processors: { options: { maxBufferSize?: number }; push: (data: AudioData) => void; end: () => void }[] = [];
	const previous = Object.getOwnPropertyDescriptor(globalThis, "MediaStreamTrackProcessor");
	class Processor {
		readable: ReadableStream<AudioData>;
		constructor(options: { maxBufferSize?: number }) {
			let controller!: ReadableStreamDefaultController<AudioData>;
			this.readable = new ReadableStream({
				start(c) {
					controller = c;
				},
			});
			processors.push({
				options,
				push: (data) => controller.enqueue(data),
				end: () => controller.close(),
			});
		}
	}
	Object.defineProperty(globalThis, "MediaStreamTrackProcessor", {
		configurable: true,
		writable: true,
		value: Processor,
	});
	return {
		processors,
		[Symbol.dispose]() {
			if (previous) Object.defineProperty(globalThis, "MediaStreamTrackProcessor", previous);
			else Reflect.deleteProperty(globalThis, "MediaStreamTrackProcessor");
		},
	};
}

// Captures through a fake processor, collecting each frame's span in microseconds.
async function processed(props: { sampleRate?: number; channelCount?: number } = {}) {
	const capture = new Capture({ enabled: true, source: new Signal(fakeSource()) as never, ...props });
	await settle();
	const effect = new Effect();
	const reader = capture.out.frames.peek()?.subscribe(effect).getReader();
	if (!reader) throw new Error("no capture frames");
	const frames: { start: number; end: number; channels: number }[] = [];
	void (async () => {
		for (;;) {
			const { value } = await reader.read();
			if (!value) return;
			const start = value.timestamp.asMicros();
			const rate = capture.out.format.peek()?.sampleRate ?? Number.NaN;
			const end = start + (value.channels[0].length / rate) * 1_000_000;
			frames.push({ start, end, channels: value.channels.length });
		}
	})();
	return {
		capture,
		frames,
		gaps: () =>
			frames
				.slice(1)
				.map((frame, i) => frame.start - frames[i].end)
				.filter((gap) => Math.abs(gap) > 1),
		async close() {
			effect.close();
			capture.close();
			await settle();
			// As above: leave the next Manual clock a fresh media timeline.
			MediaClock.now();
		},
	};
}

// A 10 ms block stamped `timestamp` milliseconds from whatever origin the track counts from.
function block(timestamp: number, { sampleRate = 48_000, channels = 1 } = {}): AudioData {
	const numberOfFrames = sampleRate / 100;
	return new FakeAudioData({
		format: "f32-planar",
		sampleRate,
		numberOfChannels: channels,
		numberOfFrames,
		timestamp: timestamp * 1_000,
		data: new Float32Array(numberOfFrames).fill(0.5),
	});
}

const BLOCK = Duration.millis(10);

test("a track processor stamps each block when it arrived, before any gesture", async () => {
	using webaudio = installGatedWebAudio();
	using chromium = installTrackProcessor();
	const run = await processed();
	try {
		const arrivals: number[] = [];
		for (let i = 0; i < 300; i++) {
			arrivals.push(MediaClock.now().asMicros());
			chromium.processors[0].push(block(90_000 + i * 10));
			await settle();
			clock.jump(BLOCK);
		}
		expect(run.frames).toHaveLength(300);
		expect(run.gaps()).toEqual([]);
		// The resampler holds its 12 sample lookahead back, so each frame starts that much earlier.
		for (const [i, { start }] of run.frames.entries()) {
			if (i > 0) expect(Math.abs(start - (arrivals[i] - (12 / 48_000) * 1_000_000))).toBeLessThan(1);
		}
		// The graph waits for its gesture and builds no worklet, yet its head is there to tap.
		expect(webaudio.contexts[0].state).toBe("suspended");
		expect(webaudio.worklets).toHaveLength(0);
		expect<unknown>(run.capture.out.root.peek()).toBe(webaudio.roots[0]);
		expect(run.capture.blocked.peek()).toBeUndefined();
		expect(run.capture.out.format.peek()).toEqual({ sampleRate: 48_000, channelCount: 1 });
	} finally {
		await run.close();
	}
	expect(run.capture.out.root.peek()).toBeUndefined();
	expect(run.capture.out.format.peek()).toBeUndefined();
	expect(run.capture.out.frames.peek()).toBeUndefined();
});

test("a track processor's backlog keeps its timeline through a stalled page", async () => {
	using _webaudio = installGatedWebAudio();
	using chromium = installTrackProcessor();
	const run = await processed();
	try {
		const [processor] = chromium.processors;
		let i = 0;
		const live = async (count: number) => {
			for (const end = i + count; i < end; i++) {
				processor.push(block(i * 10));
				await settle();
				clock.jump(BLOCK);
			}
		};
		await live(500);
		// The page stalls five seconds, then reads everything the processor held.
		clock.jump(Duration.secs(5));
		for (const end = i + 500; i < end; i++) {
			processor.push(block(i * 10));
			await settle();
		}
		await live(1);
		// The backlog drains over several host tasks.
		for (let task = 0; task < 60; task++) await yieldNow();
		await live(499);
		expect(processor.options.maxBufferSize).toBeGreaterThanOrEqual(500);
		expect(run.frames).toHaveLength(1_500);
		expect(run.gaps()).toEqual([]);
		expect(Math.abs((run.frames.at(-1)?.end ?? 0) - MediaClock.now().asMicros())).toBeLessThan(1_000);
	} finally {
		await run.close();
	}
});

test("a track processor's backlog drains in one burst without losing a block", async () => {
	using _webaudio = installGatedWebAudio();
	using chromium = installTrackProcessor();
	const run = await processed();
	try {
		const [processor] = chromium.processors;
		const drained = async () => {
			for (let i = 0; i < 60; i++) {
				await yieldNow();
				clock.jump(Duration.millis(1));
			}
		};
		// The page is busy as the track opens, and later for five seconds.
		const origin = MediaClock.now().asMicros();
		clock.jump(Duration.millis(200));
		for (let i = 0; i <= 20; i++) processor.push(block(i * 10));
		await drained();
		expect(run.frames).toHaveLength(21);
		expect(Math.abs(run.frames[0].start - origin)).toBeLessThan(1_000);

		clock.jump(Duration.millis(5_000 - 60));
		for (let i = 21; i <= 520; i++) processor.push(block(i * 10));
		await drained();
		expect(run.frames).toHaveLength(521);
		expect(run.gaps()).toEqual([]);
	} finally {
		await run.close();
	}
});

test("a track processor's blocks held after a stalled page count as captured", async () => {
	using _webaudio = installGatedWebAudio();
	using chromium = installTrackProcessor();
	const run = await processed();
	try {
		const [processor] = chromium.processors;
		clock.jump(Duration.millis(200));
		for (let i = 0; i <= 15; i++) processor.push(block(i * 10));
		let settled = false;
		const placed = run.capture.placed().then(() => {
			settled = true;
		});
		await yieldNow();
		await yieldNow();
		expect(settled).toBe(false);
		await clock.advance(Duration.millis(5));
		await placed;
		expect(run.frames).toHaveLength(16);
	} finally {
		await run.close();
	}
});

test("a track processor that delivers nothing still reports a format", async () => {
	using _webaudio = installGatedWebAudio();
	using chromium = installTrackProcessor();
	const run = await processed();
	try {
		expect(run.capture.out.format.peek()).toBeUndefined();
		clock.jump(Duration.secs(1));
		await settle();
		expect(run.capture.out.format.peek()).toEqual({ sampleRate: 48_000, channelCount: 1 });
		chromium.processors[0].push(block(0, { channels: 2 }));
		await settle();
		clock.jump(BLOCK);
		await settle();
		expect(run.capture.out.format.peek()).toEqual({ sampleRate: 48_000, channelCount: 2 });
	} finally {
		await run.close();
	}
});

// A page-fed track, such as a voice agent's, delivers nothing between utterances.
test("a track processor's timeline jumps a sleep or a pause at once", async () => {
	using _webaudio = installGatedWebAudio();
	for (const idle of ["sleep", "pause", "uncounted pause"] as const) {
		using chromium = installTrackProcessor();
		const run = await processed();
		try {
			const [processor] = chromium.processors;
			// Some pages count samples, so their timestamps stand still through a pause.
			let samples = 0;
			const stamp = () => (idle === "uncounted pause" ? samples++ * 10 : MediaClock.now().asMillis());
			const live = async () => {
				for (let i = 0; i < 200; i++) {
					processor.push(block(stamp()));
					await settle();
					clock.jump(BLOCK);
				}
			};
			await live();
			if (idle === "sleep") clock.suspend(Duration.secs(4));
			else clock.jump(Duration.secs(4));
			await live();
			const gaps = run.gaps();
			expect(gaps).toHaveLength(1);
			expect(Math.abs(gaps[0] - 4_000_000)).toBeLessThan(1_000);
			// The gap lands on the first block after it, not a window later.
			expect(run.frames[200].start - run.frames[199].end).toBe(gaps[0]);
		} finally {
			await run.close();
		}
	}
});

test("a track processor converts the rate and layout, live, on one timeline", async () => {
	using _webaudio = installGatedWebAudio();
	using chromium = installTrackProcessor();
	const run = await processed();
	try {
		const [processor] = chromium.processors;
		let i = 0;
		const live = async (options: { sampleRate?: number; channels?: number }) => {
			for (const end = i + 100; i < end; i++) {
				processor.push(block(i * 10, options));
				await settle();
				clock.jump(BLOCK);
			}
			return run.capture.out.format.peek();
		};
		// Opus has no 44.1 kHz, which a Bluetooth microphone reports.
		expect(await live({ sampleRate: 44_100, channels: 2 })).toEqual({ sampleRate: 48_000, channelCount: 2 });
		run.capture.channelCount.set(1);
		expect(await live({ sampleRate: 44_100, channels: 2 })).toEqual({ sampleRate: 48_000, channelCount: 1 });
		run.capture.sampleRate.set(24_000);
		expect(await live({ sampleRate: 48_000, channels: 1 })).toEqual({ sampleRate: 24_000, channelCount: 1 });
		expect(chromium.processors).toHaveLength(1);

		// Each new format's filter opens on the old one's end, so only its lookahead can overlap.
		for (const gap of run.gaps()) expect(Math.abs(gap)).toBeLessThan(1_000);
		expect(Math.abs((run.frames.at(-1)?.end ?? 0) - MediaClock.now().asMicros())).toBeLessThan(5_000);
	} finally {
		await run.close();
	}
});
