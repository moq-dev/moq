import { afterEach, beforeEach, expect, mock, test } from "bun:test";
import { Duration, type Installed, Instant } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { FakeVideoEncoder, FakeVideoFrame as Frame } from "@moq/common/media.test";
import { stubGlobals } from "@moq/common/test";
import * as Moq from "@moq/net";
import { Effect, Signal } from "@moq/signals";
import type { StreamTrack } from "./types.ts";

// A probe chunk's bytes: an Annex B start code, which the probe requires of H.264 and HEVC.
const ANNEX_B = { byteLength: 4, copyTo: (dest: Uint8Array) => dest.set([0, 0, 0, 1]) };

mock.module("./capture-worker.ts?worklet", () => ({ default: async () => "blob:fake-worker" }));
const { Capture } = await import("./capture.ts");
const { Encoder } = await import("./encoder.ts");
const { Renderer } = await import("../preview.ts");

let clock: Manual;
let installed: Installed;
beforeEach(() => {
	clock = new Manual();
	installed = clock.install();
});
afterEach(() => {
	installed.close();
});

/** Set the test's Manual clock to `ms`, moved forward the way a mocked `performance.now()` was. */
function manualAt(ms: number) {
	const set = (to: number) => clock.jump(Duration.millis(to).sub(clock.now().since(Instant.ZERO)));
	set(ms);
	return { set, close: () => {}, [Symbol.dispose]: () => {} };
}

class Track extends EventTarget {
	readyState: MediaStreamTrackState = "live";
	enabled = true;
	clone() {
		return new Track();
	}
	stop() {
		this.readyState = "ended";
	}
	getConstraints() {
		return {};
	}
	getSettings() {
		return { width: 1280, height: 720 };
	}
}

function camera() {
	const inputs: { track: Track; controller: ReadableStreamDefaultController<VideoFrame> }[] = [];
	Frame.all = [];
	const globals = stubGlobals({
		VideoFrame: Frame,
		MediaStreamTrackProcessor: class {
			readonly readable: ReadableStream<VideoFrame>;
			constructor({ track }: { track: Track }) {
				this.readable = new ReadableStream({
					start(controller) {
						inputs.push({ track, controller });
					},
				});
			}
		},
	});
	return { ...globals, inputs, track: new Track() as unknown as StreamTrack };
}

test("a camera clock rewind through Capture opens a keyframe and preserves cadence", async () => {
	using input = camera();
	const frames: { timestamp: number; key: boolean }[] = [];
	using _globals = stubGlobals({
		VideoEncoder: class extends FakeVideoEncoder {
			override encode(frame: VideoFrame, options: VideoEncoderEncodeOptions) {
				frames.push({ timestamp: frame.timestamp, key: !!options.keyFrame });
				super.encode(frame, options);
			}
		},
	});
	const capture = new Capture({ source: input.track });
	const reader = new Effect();
	const track = new Moq.Track.Producer("video", { timescale: Moq.Time.Timescale.MICRO });
	const encoder = new Encoder("video", {
		broadcast: {
			video: () => ({
				slot: new Signal(undefined),
				config: new Signal(undefined),
				stats: new Signal(undefined),
				failure: new Signal(undefined),
				track: new Signal(track),
				join: new Signal(undefined),
				close() {},
			}),
			in: { bandwidth: new Signal(undefined) },
			out: { join: new Signal(undefined) },
		} as never,
		capture,
		config: { frameRate: 30 },
	});
	try {
		await settle();
		const fanout = capture.out.frames.peek();
		fanout?.subscribe(reader);
		const { controller } = input.inputs[0];
		controller.enqueue(new Frame(600_000_000) as unknown as VideoFrame);
		await clock.advance(Duration.millis(100));
		expect(encoder.out.resolved.peek()).toBeDefined();
		controller.enqueue(new Frame(600_100_000) as unknown as VideoFrame);
		await clock.advance(Duration.micros(33_333));
		expect(frames.at(-1)?.key).toBe(true);
		frames.length = 0;
		for (const stamp of [600_133_333, 0, 33_333]) {
			controller.enqueue(new Frame(stamp) as unknown as VideoFrame);
			await clock.advance(Duration.micros(33_333));
		}
		expect(capture.out.frames.peek()).toBe(fanout);
		expect(frames.map((frame) => frame.key)).toEqual([false, true, false]);
		expect(frames[2].timestamp - frames[1].timestamp).toBe(33_333);
	} finally {
		reader.close();
		encoder.close();
		capture.close();
		track.close();
	}
});

test("capture resamples live scale when frame dimensions stay unchanged", async () => {
	using input = camera();
	let scale = 2;
	const capture = new Capture({
		source: {
			track: input.track,
			get scale() {
				return scale;
			},
		},
	});
	const consumer = new Effect();
	try {
		await settle();
		capture.out.frames.peek()?.subscribe(consumer);
		const { controller } = input.inputs[0];
		let changed = capture.out.display.changed();
		controller.enqueue(new Frame() as unknown as VideoFrame);
		expect(await changed).toMatchObject({ width: 1920, height: 1080, scale: 2 });
		scale = 1;
		changed = capture.out.display.changed();
		controller.enqueue(new Frame() as unknown as VideoFrame);
		expect(await changed).toMatchObject({ width: 1920, height: 1080, scale: 1 });
	} finally {
		consumer.close();
		capture.close();
	}
});

// Let signal effects settle without waiting on the wall clock.
async function settle(times = 20): Promise<void> {
	for (let i = 0; i < times; i++) await new Promise<void>((resolve) => queueMicrotask(resolve));
}

function sized(width: number, height: number, rotation?: number): VideoFrame {
	return Object.assign(new Frame(), { codedWidth: width, codedHeight: height, rotation }) as unknown as VideoFrame;
}

test("rotation follows the live frames, not the track's settings", async () => {
	// Safari reports the requested landscape size until the first frame, then delivers portrait.
	using input = camera();
	const orientation = new Signal(90);
	const capture = new Capture({ source: input.track, orientation });
	const consumer = new Effect();
	try {
		await settle();
		capture.out.frames.peek()?.subscribe(consumer);
		const { controller } = input.inputs[0];
		const display = capture.out.display.changed();
		controller.enqueue(sized(720, 1280));
		expect(await display).toMatchObject({ width: 720, height: 1280 });
		await settle();
		expect(capture.out.rotation.peek()).toBe(0);

		// A sideways landscape picture on a portrait screen takes the screen's turn.
		let rotation = capture.out.rotation.changed();
		controller.enqueue(sized(1280, 720));
		expect(await rotation).toBe(90);

		rotation = capture.out.rotation.changed();
		orientation.set(270);
		expect(await rotation).toBe(270);

		rotation = capture.out.rotation.changed();
		orientation.set(0);
		expect(await rotation).toBe(0);

		// A frame that declares its own rotation wins over the screen, and readers get it untagged so
		// they turn it only once.
		orientation.set(270);
		expect(await capture.out.rotation.changed()).toBe(270);
		rotation = capture.out.rotation.changed();
		controller.enqueue(sized(1280, 720, 90));
		expect(await rotation).toBe(90);

		const effect = new Effect();
		try {
			const reader = capture.out.frames.peek()?.subscribe(effect).getReader();
			const held = (await reader?.read())?.value as unknown as Frame | undefined;
			expect(held?.rotation).toBe(0);
			held?.close();
		} finally {
			effect.close();
		}

		// A browser that reports an upright frame is believed, even on a portrait screen.
		rotation = capture.out.rotation.changed();
		controller.enqueue(sized(1280, 720, 0));
		expect(await rotation).toBe(0);
	} finally {
		consumer.close();
		capture.close();
	}
	expect(capture.out.rotation.peek()).toBe(0);
});

// Installs Frame as the global VideoFrame and returns a FrameSource fed by hand.
function frameSource() {
	const original = Object.getOwnPropertyDescriptor(globalThis, "VideoFrame");
	Object.defineProperty(globalThis, "VideoFrame", { configurable: true, value: Frame, writable: true });
	Frame.all = [];

	let controller!: ReadableStreamDefaultController<VideoFrame>;
	const frames = new ReadableStream<VideoFrame>({
		start: (c) => {
			controller = c;
		},
	});

	return {
		source: { frames, frameRate: 30 },
		push: (timestamp: number) => controller.enqueue(new Frame(undefined, { timestamp }) as unknown as VideoFrame),
		end: () => controller.close(),
		fail: (error: Error) => controller.error(error),
		[Symbol.dispose]() {
			if (original) Object.defineProperty(globalThis, "VideoFrame", original);
			else Reflect.deleteProperty(globalThis, "VideoFrame");
		},
	};
}

// Let the capture pump drain everything pushed so far. The pipeline runs on promises alone, so one
// macrotask turn settles every microtask queued before it, with no wall-clock wait.
const flush = () => new Promise((resolve) => setImmediate(resolve));

const open = () => Frame.all.filter((frame) => !frame.closed);

test("a reader attaching to a still source starts with the current picture, stamped now", async () => {
	using input = frameSource();
	const clock = manualAt(1_000);
	const capture = new Capture({ source: input.source });
	const effect = new Effect();

	try {
		// The only frame the source sends, with nobody reading yet.
		input.push(1_000_000);
		await flush();

		// Attach 90s later.
		clock.set(91_000);
		const fanout = capture.out.frames.peek();
		if (!fanout) throw new Error("no fanout");
		const reader = fanout.subscribe(effect).getReader();

		const first = (await reader.read()).value as unknown as Frame;
		expect(first.timestamp).toBe(91_000_000);
		first.close();

		// Captured before the copy's stamp, so it would run time backwards: skipped.
		input.push(90_999_000);
		input.push(91_033_000);
		const next = (await reader.read()).value as unknown as Frame;
		expect(next.timestamp).toBe(91_033_000);
		next.close();
	} finally {
		effect.close();
		capture.close();
		clock.close();
	}

	expect(open()).toEqual([]);
});

test("a reader attaching after another never starts below what that one read", async () => {
	using input = frameSource();
	// The capture clock runs 200ms ahead of the installed clock, as it does when the first frame,
	// which anchors the capture clock, arrived late.
	const clock = manualAt(1_000);
	const capture = new Capture({ source: input.source });
	const first = new Effect();
	const second = new Effect();

	try {
		const fanout = capture.out.frames.peek() ?? (await capture.out.frames.changed());
		if (!fanout) throw new Error("no fanout");

		const before = fanout.subscribe(first).getReader();
		input.push(1_200_000);
		const read = (await before.read()).value as unknown as Frame;
		expect(read.timestamp).toBe(1_200_000);
		read.close();
		first.close();

		// A demand gap shorter than the clocks' offset.
		clock.set(1_050);
		const after = fanout.subscribe(second).getReader();
		const resumed = (await after.read()).value as unknown as Frame;
		expect(resumed.timestamp).toBe(1_250_000);
		resumed.close();
	} finally {
		second.close();
		capture.close();
		clock.close();
	}

	expect(open()).toEqual([]);
});

test("a reader attaching to a frame held late still starts at now", async () => {
	using input = frameSource();
	// The frame reached the fanout 200ms after its stamp, as on a busy main thread.
	const clock = manualAt(1_200);
	const capture = new Capture({ source: input.source });
	const first = new Effect();
	const second = new Effect();

	try {
		const fanout = capture.out.frames.peek() ?? (await capture.out.frames.changed());
		if (!fanout) throw new Error("no fanout");

		const before = fanout.subscribe(first).getReader();
		input.push(1_000_000);
		(await before.read()).value?.close();
		first.close();

		clock.set(1_250);
		const after = fanout.subscribe(second).getReader();
		const resumed = (await after.read()).value as unknown as Frame;
		expect(resumed.timestamp).toBe(1_250_000);
		resumed.close();
	} finally {
		second.close();
		capture.close();
		clock.close();
	}

	expect(open()).toEqual([]);
});

test("a replay never starts below an earlier replay", async () => {
	using input = frameSource();
	const advance = (ms: number) => clock.jump(Duration.millis(ms));
	const capture = new Capture({ source: input.source });
	const watch = new Effect();
	const first = new Effect();
	const second = new Effect();

	try {
		const fanout = capture.out.frames.peek() ?? (await capture.out.frames.changed());
		if (!fanout) throw new Error("no fanout");
		// Reads every live frame, so awaiting it proves the fanout held that frame.
		const live = fanout.subscribe(watch).getReader();

		// Capture stamps 200ms ahead of the clock.
		advance(1_000);
		input.push(1_200_000);
		(await live.read()).value?.close();

		advance(50);
		const before = fanout.subscribe(first).getReader();
		const replayed = (await before.read()).value as unknown as Frame;
		expect(replayed.timestamp).toBe(1_250_000);
		replayed.close();
		first.close();

		// The next frame reaches the fanout late, so it holds a stamp below that replay.
		advance(50);
		input.push(1_210_000);
		(await live.read()).value?.close();

		advance(1);
		const after = fanout.subscribe(second).getReader();
		const resumed = (await after.read()).value as unknown as Frame;
		expect(resumed.timestamp).toBe(1_250_000);
		resumed.close();
	} finally {
		watch.close();
		second.close();
		capture.close();
	}

	expect(open()).toEqual([]);
});

test("the held frame is closed when replaced, when an unread copy is dropped, and on close", async () => {
	using input = frameSource();
	const capture = new Capture({ source: input.source });

	const watch = new Effect();
	await settle();
	const reader = capture.out.frames.peek()?.subscribe(watch).getReader();
	input.push(1_000);
	(await reader?.read())?.value?.close();
	input.push(2_000);
	(await reader?.read())?.value?.close();
	watch.close();
	await flush();

	// Only the newest is held after the reader leaves.
	expect(open()).toHaveLength(1);

	// A reader that leaves without reading its copy releases it.
	const effect = new Effect();
	capture.out.frames.peek()?.subscribe(effect);
	expect(open()).toHaveLength(2);
	effect.close();
	expect(open()).toHaveLength(1);

	capture.close();
	expect(open()).toEqual([]);
});

test("a failed capture releases held and unread replays before readers see the error", async () => {
	using input = frameSource();
	const capture = new Capture({ source: input.source });
	const effect = new Effect();
	try {
		const frames = await capture.out.frames.changed();
		if (!frames) throw new Error("no fanout");
		const reader = frames.subscribe(effect).getReader();
		input.push(1_000);
		(await reader.read()).value?.close();
		const unread = frames.subscribe(effect).getReader();
		expect(open()).toHaveLength(2);
		const error = new Error("capture failed");
		input.fail(error);
		await expect(reader.read()).rejects.toBe(error);
		expect(open()).toEqual([]);
		await expect(unread.read()).rejects.toBe(error);
		await expect(frames.subscribe(effect).getReader().read()).rejects.toBe(error);
	} finally {
		effect.close();
		capture.close();
	}
});

test("a source that ends releases the held frame and still drains queued frames", async () => {
	using input = frameSource();
	const capture = new Capture({ source: input.source });
	const effect = new Effect();
	const late = new Effect();

	try {
		await settle();
		const reader = capture.out.frames.peek()?.subscribe(effect).getReader();
		if (!reader) throw new Error("no fanout");
		input.push(1_000);
		input.end();
		await flush();

		// Only the reader's queued copy is left open: the held original is released.
		expect(open()).toHaveLength(1);

		// A reader attaching after the end gets no stale replay.
		const after = capture.out.frames.peek()?.subscribe(late).getReader();
		expect((await after?.read())?.done).toBe(true);

		const last = await reader.read();
		expect(last.value?.timestamp).toBe(1_000);
		last.value?.close();
		expect((await reader.read()).done).toBe(true);
		expect(open()).toEqual([]);
	} finally {
		effect.close();
		late.close();
		capture.close();
	}
});

test("closing the capture releases a copy its reader never read", async () => {
	using input = frameSource();
	const capture = new Capture({ source: input.source });
	const effect = new Effect();

	try {
		input.push(1_000);
		await flush();

		const reader = capture.out.frames.peek()?.subscribe(effect).getReader();
		if (!reader) throw new Error("no fanout");

		// The reader outlives the capture, like the fanout's own queued frames.
		capture.close();
		expect(open()).toEqual([]);
		expect((await reader.read()).done).toBe(true);
	} finally {
		effect.close();
	}
});

// https://github.com/moq-dev/moq/issues/4778
test("an encoder resuming on a still source encodes a keyframe of the current picture, stamped now", async () => {
	using input = frameSource();
	const clock = manualAt(1_000);

	const keys: number[] = [];
	class RecordingVideoEncoder {
		state: CodecState = "unconfigured";
		#output: VideoEncoderInit["output"];
		#codec?: string;

		constructor(init: VideoEncoderInit) {
			this.#output = init.output;
		}

		static async isConfigSupported(config: VideoEncoderConfig): Promise<{ supported: boolean }> {
			return { supported: config.codec.startsWith("avc1") };
		}

		configure(config: VideoEncoderConfig): void {
			this.state = "configured";
			this.#codec = config.codec;
		}

		encode(frame: VideoFrame, options?: VideoEncoderEncodeOptions): void {
			if (options?.keyFrame) keys.push(frame.timestamp);
		}

		// Only the probe flushes; report the configured codec, as Chrome does.
		async flush(): Promise<void> {
			const chunk = { type: "key", timestamp: 0, ...ANNEX_B };
			this.#output(chunk as never, { decoderConfig: { codec: this.#codec } } as never);
		}

		close(): void {
			this.state = "closed";
		}
	}
	const original = Object.getOwnPropertyDescriptor(globalThis, "VideoEncoder");
	Object.defineProperty(globalThis, "VideoEncoder", {
		configurable: true,
		value: RecordingVideoEncoder,
		writable: true,
	});

	const capture = new Capture({ source: input.source });
	const track = new Moq.Track.Producer("video", { timescale: Moq.Time.Timescale.MILLI });
	// No subscriber yet, so the encoder idles while the source sends its only frame.
	const live = new Signal<Moq.Track.Producer | undefined>(undefined);
	const rendition = {
		slot: new Signal(undefined),
		config: new Signal(undefined),
		stats: new Signal(undefined),
		failure: new Signal(undefined),
		track: live,
		join: new Signal(undefined),
		close: () => {},
	};
	const encoder = new Encoder("video", {
		enabled: true,
		broadcast: {
			video: () => rendition,
			in: { bandwidth: new Signal(undefined) },
			out: { join: new Signal(undefined) },
		} as never,
		capture,
	});

	try {
		input.push(1_000_000);
		// Wait for the probe to resolve a config from the captured dimensions.
		for (let i = 0; i < 50 && !encoder.out.resolved.peek(); i++) await flush();
		expect(encoder.out.resolved.peek()).toBeDefined();

		// Drop the probe's own encode.
		keys.length = 0;

		clock.set(91_000);
		live.set(track);
		await flush();

		expect(keys).toEqual([91_000_000]);
	} finally {
		encoder.close();
		capture.close();
		track.finish();
		track.close();
		clock.close();
		if (original) Object.defineProperty(globalThis, "VideoEncoder", original);
		else Reflect.deleteProperty(globalThis, "VideoEncoder");
	}
});

// Detaches a reader at every microtask offset after a push, since a demand gap or a hidden preview can
// land anywhere while a frame crosses the capture. A frame already read is the reader's to close, even
// when the teardown wins, so only the capture's held picture stays open between readers.
async function sweep(input: ReturnType<typeof frameSource>, attach: (attached: boolean) => void): Promise<void> {
	let timestamp = 2_000_000;
	for (let yields = 0; yields < 40; yields++) {
		attach(true);
		await flush();

		timestamp += 100_000;
		input.push(timestamp);
		for (let i = 0; i < yields; i++) await Promise.resolve();
		attach(false);
		await flush();

		expect({ yields, open: open().length }).toEqual({ yields, open: 1 });
	}
}

test("a preview hidden while a frame is in flight closes that frame", async () => {
	using input = frameSource();
	const capture = new Capture({ source: input.source });
	const enabled = new Signal(false);
	const preview = new Renderer({ frames: capture.out.frames, enabled });

	try {
		input.push(1_000_000);
		await flush();
		await sweep(input, (attached) => enabled.set(attached));
	} finally {
		preview.close();
		capture.close();
	}
	expect(open()).toEqual([]);
});

test("an encoder torn down while a frame is in flight closes that frame", async () => {
	using input = frameSource();

	class NullVideoEncoder {
		state: CodecState = "unconfigured";
		#output: VideoEncoderInit["output"];
		#codec?: string;

		constructor(init: VideoEncoderInit) {
			this.#output = init.output;
		}

		static async isConfigSupported(config: VideoEncoderConfig): Promise<{ supported: boolean }> {
			return { supported: config.codec.startsWith("avc1") };
		}

		configure(config: VideoEncoderConfig): void {
			this.state = "configured";
			this.#codec = config.codec;
		}

		encode(): void {}

		// Only the probe flushes; report the configured codec, as Chrome does.
		async flush(): Promise<void> {
			const chunk = { type: "key", timestamp: 0, ...ANNEX_B };
			this.#output(chunk as never, { decoderConfig: { codec: this.#codec } } as never);
		}

		close(): void {
			this.state = "closed";
		}
	}
	const original = Object.getOwnPropertyDescriptor(globalThis, "VideoEncoder");
	Object.defineProperty(globalThis, "VideoEncoder", { configurable: true, value: NullVideoEncoder, writable: true });

	const capture = new Capture({ source: input.source });
	const track = new Moq.Track.Producer("video", { timescale: Moq.Time.Timescale.MILLI });
	const live = new Signal<Moq.Track.Producer | undefined>(undefined);
	const rendition = {
		slot: new Signal(undefined),
		config: new Signal(undefined),
		stats: new Signal(undefined),
		failure: new Signal(undefined),
		track: live,
		join: new Signal(undefined),
		close: () => {},
	};
	const encoder = new Encoder("video", {
		enabled: true,
		broadcast: {
			video: () => rendition,
			in: { bandwidth: new Signal(undefined) },
			out: { join: new Signal(undefined) },
		} as never,
		capture,
	});

	try {
		input.push(1_000_000);
		for (let i = 0; i < 50 && !encoder.out.resolved.peek(); i++) await flush();
		expect(encoder.out.resolved.peek()).toBeDefined();

		await sweep(input, (attached) => live.set(attached ? track : undefined));
	} finally {
		encoder.close();
		capture.close();
		track.finish();
		track.close();
		if (original) Object.defineProperty(globalThis, "VideoEncoder", original);
		else Reflect.deleteProperty(globalThis, "VideoEncoder");
	}
	expect(open()).toEqual([]);
});

test("capture parks after its bootstrap and last reader, and cancels while parked", async () => {
	using _input = frameSource();
	using _clock = manualAt(0);
	let pulls = 0;
	let cancelled = false;
	let deliver!: (timestamp: number) => void;
	const frames = new ReadableStream<VideoFrame>(
		{
			pull(controller) {
				pulls++;
				return new Promise<void>((resolve) => {
					deliver = (timestamp) => {
						controller.enqueue(new Frame(undefined, { timestamp }) as unknown as VideoFrame);
						resolve();
					};
				});
			},
			cancel() {
				cancelled = true;
			},
		},
		{ highWaterMark: 0 },
	);
	const capture = new Capture({ source: { frames } });
	const first = new Effect();
	const second = new Effect();
	try {
		await flush();
		expect(pulls).toBe(1);
		deliver(1_000);
		await flush();
		expect(pulls).toBe(1);
		expect(open()).toHaveLength(1);

		const fanout = capture.out.frames.peek();
		if (!fanout) throw new Error("missing fanout");
		const a = fanout.subscribe(first).getReader();
		const b = fanout.subscribe(second).getReader();
		(await a.read()).value?.close();
		(await b.read()).value?.close();
		await flush();
		expect(pulls).toBe(2);

		// One reader leaving does not stop another's capture.
		first.close();
		deliver(2_000);
		(await b.read()).value?.close();
		await flush();
		expect(pulls).toBe(3);

		// Stream cancellation and effect teardown must remove demand only once.
		await b.cancel();
		second.close();
		deliver(3_000);
		await flush();
		expect(pulls).toBe(3);
		expect(open()).toHaveLength(1);

		const resumed = new Effect();
		try {
			const reader = fanout.subscribe(resumed).getReader();
			(await reader.read()).value?.close();
			await flush();
			expect(pulls).toBe(4);
			deliver(4_000);
			(await reader.read()).value?.close();
			resumed.close();
			// Settle the read that was already in flight when demand went away.
			await flush();
			if (pulls === 5) deliver(5_000);
			await flush();
		} finally {
			resumed.close();
		}
	} finally {
		first.close();
		second.close();
		capture.close();
	}
	await flush();
	expect(cancelled).toBe(true);
	expect(open()).toEqual([]);
});

test("losing the preview before the first picture still supplies the encoder dimensions", async () => {
	using input = camera();
	const capture = new Capture({ source: input.track });
	const preview = new Effect();
	try {
		const fanout = await capture.out.frames.changed();
		if (!fanout) throw new Error("no fanout");
		fanout.subscribe(preview);
		await flush();
		preview.close();
		input.inputs[0].controller.enqueue(sized(640, 480));
		await flush();
		expect(capture.out.display.peek()).toMatchObject({ width: 640, height: 480 });
		expect(input.inputs[0].track.readyState).toBe("ended");
	} finally {
		preview.close();
		capture.close();
	}
	expect(open()).toEqual([]);
});

test("capture releases idle clones, restarts on demand and never reopens a stopped track", async () => {
	using input = camera();
	const { track, inputs } = input;
	const capture = new Capture({ source: track });
	const effect = new Effect();
	try {
		const fanout = await capture.out.frames.changed();
		if (!fanout) throw new Error("no fanout");
		inputs[0].controller.enqueue(sized(640, 480));
		await flush();
		expect(inputs[0].track.readyState).toBe("ended");
		expect(track.readyState).toBe("live");

		const first = fanout.subscribe(effect).getReader();
		(await first.read()).value?.close();
		await flush();
		expect(inputs).toHaveLength(2);
		await first.cancel();
		const resumed = fanout.subscribe(effect).getReader();
		(await resumed.read()).value?.close();
		// The new reader can replay while the old processor drains, but can't open a third clone yet.
		expect(inputs).toHaveLength(2);
		const late = sized(800, 600);
		inputs[1].controller.enqueue(late);
		await flush();
		expect((late as unknown as Frame).closed).toBe(true);
		expect(inputs[1].track.readyState).toBe("ended");
		expect(inputs).toHaveLength(3);
		clock.jump(Duration.millis(50));
		inputs[2].controller.enqueue(sized(1280, 720));
		const live = (await resumed.read()).value;
		expect(live?.codedWidth).toBe(1280);
		live?.close();

		await resumed.cancel();
		await clock.advance(Duration.millis(150));
		expect(inputs[2].track.readyState).toBe("ended");
		track.stop();
		expect((await fanout.subscribe(effect).getReader().read()).done).toBe(true);
		expect(inputs).toHaveLength(3);
	} finally {
		effect.close();
		capture.close();
	}
	expect(open()).toEqual([]);
});

test("muting a track mid-read drops its in-flight picture and mirrors enabled on the next pull", async () => {
	using input = camera();
	const capture = new Capture({ source: input.track });
	const effect = new Effect();
	try {
		const fanout = await capture.out.frames.changed();
		if (!fanout) throw new Error("no fanout");
		const reader = fanout.subscribe(effect).getReader();
		await flush();
		const { controller, track } = input.inputs[0];
		input.track.enabled = false;
		controller.enqueue(sized(640, 480));
		await flush();
		expect(track.enabled).toBe(false);
		expect(capture.out.display.peek()).toBeUndefined();
		controller.enqueue(sized(1280, 720));
		const muted = (await reader.read()).value;
		expect(muted?.codedWidth).toBe(1280);
		muted?.close();
		controller.close();
	} finally {
		effect.close();
		capture.close();
	}
	await flush();
	expect(open()).toEqual([]);
});

test("a still track follows mute, unmute and stop without another source picture", async () => {
	using input = camera();
	const capture = new Capture({ source: input.track });
	const effect = new Effect();
	try {
		const fanout = await capture.out.frames.changed();
		if (!fanout) throw new Error("no fanout");
		const reader = fanout.subscribe(effect).getReader();
		const { controller, track } = input.inputs[0];
		controller.enqueue(sized(640, 480));
		(await reader.read()).value?.close();
		await flush();
		const before = Frame.all.length;
		input.track.enabled = false;
		await clock.advance(Duration.millis(500));
		expect(track.enabled).toBe(false);
		expect(Frame.all.length).toBe(before);

		input.track.enabled = true;
		await clock.advance(Duration.millis(250));
		expect(track.enabled).toBe(true);
		const repeat = (await reader.read()).value;
		expect(repeat?.timestamp).toBe(750_000);
		repeat?.close();

		input.track.enabled = false;
		await clock.advance(Duration.millis(250));
		input.track.stop();
		await clock.advance(Duration.millis(400));
		expect(track.readyState).toBe("ended");
		expect((await reader.read()).done).toBe(true);
	} finally {
		effect.close();
		capture.close();
	}
	expect(open()).toEqual([]);
});

test("a stopped track stops repeating its last picture", async () => {
	using input = camera();
	clock.jump(Duration.secs(1));
	const capture = new Capture({ source: input.track });
	const effect = new Effect();
	try {
		const fanout = capture.out.frames.peek() ?? (await capture.out.frames.changed());
		if (!fanout) throw new Error("no fanout");
		const reader = fanout.subscribe(effect).getReader();
		const read = async () => {
			const frame = (await clock.drive(reader.read())).value as unknown as Frame;
			frame.close();
			return frame.timestamp;
		};

		input.inputs[0].controller.enqueue(new Frame(undefined, { timestamp: 5 }) as unknown as VideoFrame);
		expect(await read()).toBe(1_000_000);
		expect(await read()).toBe(1_250_000);

		// Stopping a track fires no event and, on the fallback, never ends the pending read.
		input.track.stop();
		await flush();
		const built = Frame.all.length;
		clock.jump(Duration.secs(10));
		await flush();
		expect(Frame.all.length).toBe(built);
	} finally {
		effect.close();
		capture.close();
	}

	expect(open()).toEqual([]);
});

test("a repeat after a demand gap is stamped past the new reader's replay", async () => {
	using input = frameSource();
	clock.jump(Duration.secs(1));
	const capture = new Capture({ source: input.source });
	const first = new Effect();
	const second = new Effect();
	const read = async (reader: ReadableStreamDefaultReader<VideoFrame>) => {
		const frame = (await clock.drive(reader.read())).value as unknown as Frame;
		frame.close();
		return frame.timestamp;
	};

	try {
		const fanout = capture.out.frames.peek() ?? (await capture.out.frames.changed());
		if (!fanout) throw new Error("no fanout");
		const before = fanout.subscribe(first).getReader();
		input.push(1_000_000);
		expect(await read(before)).toBe(1_000_000);

		// The last reader leaves while capture waits on a read, which outlives the park.
		await flush();
		first.close();
		clock.jump(Duration.millis(300));
		await flush();

		// That read resolves with nobody attached, and capture holds it only once demand returns.
		input.push(1_400_000);
		await flush();
		clock.jump(Duration.secs(60));
		const after = fanout.subscribe(second).getReader();
		expect(await read(after)).toBe(61_300_000);

		// The parked frame is older than the replay, so this reader skips it, and the next repeat is
		// current rather than a minute behind.
		expect(await read(after)).toBe(61_550_000);
		expect(clock.now().since(Instant.ZERO).asMicros()).toBe(61_550_000);
	} finally {
		first.close();
		second.close();
		capture.close();
	}

	expect(open()).toEqual([]);
});

test("a quiet source repeats its last picture every 250 ms on its own timeline", async () => {
	using input = frameSource();
	clock.jump(Duration.secs(1));
	const capture = new Capture({ source: input.source });
	const effect = new Effect();
	const read = async (reader: ReadableStreamDefaultReader<VideoFrame>) => {
		const frame = (await clock.drive(reader.read())).value as unknown as Frame;
		frame.close();
		return frame.timestamp;
	};

	try {
		const fanout = capture.out.frames.peek() ?? (await capture.out.frames.changed());
		if (!fanout) throw new Error("no fanout");
		const reader = fanout.subscribe(effect).getReader();

		// Capture stamps 200ms ahead of the clock.
		input.push(1_200_000);
		expect(await read(reader)).toBe(1_200_000);
		expect(await read(reader)).toBe(1_450_000);
		expect(await read(reader)).toBe(1_700_000);

		// A change postpones the next repeat.
		clock.jump(Duration.millis(100));
		input.push(1_800_000);
		expect(await read(reader)).toBe(1_800_000);
		expect(await read(reader)).toBe(2_050_000);

		// Captured before that repeat was stamped, so it goes just past it.
		input.push(2_000_000);
		expect(await read(reader)).toBe(2_050_001);

		// Nobody reading, so nothing repeats.
		effect.close();
		await flush();
		const built = Frame.all.length;
		clock.jump(Duration.secs(10));
		await flush();
		expect(Frame.all.length).toBe(built);
	} finally {
		effect.close();
		capture.close();
	}

	expect(open()).toEqual([]);
});

test("closing capture while parked closes the source frame that resolved meanwhile", async () => {
	using input = frameSource();
	clock.jump(Duration.secs(1));
	const capture = new Capture({ source: input.source });
	const first = new Effect();

	try {
		const fanout = capture.out.frames.peek() ?? (await capture.out.frames.changed());
		if (!fanout) throw new Error("no fanout");
		const reader = fanout.subscribe(first).getReader();
		input.push(1_000_000);
		(await clock.drive(reader.read())).value?.close();

		// The last reader leaves while the repeat race is open, so the pull parks with its read outstanding.
		await flush();
		first.close();
		clock.jump(Duration.millis(300));
		await flush();

		// The outstanding read resolves with nobody to pull it, then capture closes.
		input.push(1_400_000);
		await flush();
		capture.close();
		await flush();
	} finally {
		first.close();
		capture.close();
	}

	expect(open()).toEqual([]);
});

test("closes the source frame when timestamp restamping throws", async () => {
	using input = frameSource();
	clock.jump(Duration.secs(1));
	const restampError = new Error("restamp failed");
	using _globals = stubGlobals({
		VideoFrame: class ThrowingRestampFrame extends Frame {
			constructor(source: Frame | number, init?: { timestamp: number }) {
				if (source instanceof Frame && init !== undefined) throw restampError;
				super(source, init);
			}
		},
	});
	const capture = new Capture({ source: input.source });
	const effect = new Effect();

	try {
		const fanout = capture.out.frames.peek() ?? (await capture.out.frames.changed());
		if (!fanout) throw new Error("no fanout");
		const reader = fanout.subscribe(effect).getReader();

		input.push(1_000_000);
		const first = (await clock.drive(reader.read())).value;
		first?.close();

		// A duplicate timestamp forces restamping (`timestamp !== frame.timestamp`), which throws.
		input.push(1_000_000);
		const error = await clock.drive(
			reader.read().then(
				() => undefined,
				(err) => err,
			),
		);
		expect(error).toBe(restampError);
	} finally {
		effect.close();
		capture.close();
	}

	expect(open()).toEqual([]);
});
