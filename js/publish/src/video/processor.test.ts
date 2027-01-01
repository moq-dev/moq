import { afterEach, beforeEach, expect, mock, onTestFinished, test } from "bun:test";
import { getEventListeners } from "node:events";
import { Duration, type Installed, Instant, now } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { stubGlobals } from "@moq/common/test";
import * as MediaClock from "../media-clock.ts";
import type { FromWorker, ToWorker } from "./capture-worker.ts";

let clock: Manual;
let installed: Installed;
beforeEach(() => {
	clock = new Manual();
	installed = clock.install();
});
afterEach(() => {
	installed.close();
});

// Whether the fake worker claims a native MediaStreamTrackProcessor, how much its source clock
// advances per frame (WebKit's canvas tracks don't advance at all), and every worker spawned so far.
let supported = true;
// Whether the fake worker fails to load, which reports through onerror instead of a ready message.
let loadFails = false;
let advance = 1000;
// Added to each frame's arrival time, so a test can space arrivals apart by more than the clock
// resolution rather than relying on the clock ticking between microtasks.
let arrivalStep = 0;
const spawned: FakeWorker[] = [];
let holdPull: PromiseWithResolvers<FakeWorker> | undefined;

// Stands in for the real capture worker: reports support on load, then answers each pull with a
// frame whose timestamp advances by 1000us.
class FakeWorker {
	onmessage: ((event: MessageEvent<FromWorker>) => void) | null = null;
	onerror: ((event: ErrorEvent) => void) | null = null;
	onmessageerror: unknown = null;

	terminated = false;
	pulls = 0;
	started?: FakeTrack;
	readonly stop = Promise.withResolvers<void>();
	holdStop = false;

	#timestamp = 5_000_000; // the camera's own epoch, which the rewrite has to erase
	#frames = 0;
	#at = now().since(Instant.ZERO).asMillis(); // frozen, so arrivals only move by arrivalStep

	constructor() {
		spawned.push(this);
		if (loadFails) queueMicrotask(() => this.onerror?.({ message: "404" } as ErrorEvent));
		else this.#emit({ type: "ready", supported });
	}

	postMessage(msg: ToWorker): void {
		if (msg.type === "start") {
			this.started = msg.track as unknown as FakeTrack;
			return;
		}
		if (msg.type === "stop") {
			this.stop.resolve();
			if (!this.holdStop) this.finish();
			return;
		}
		if (msg.type === "enabled") {
			if (this.started) this.started.enabled = msg.enabled;
			return;
		}

		this.pulls++;
		if (holdPull) {
			holdPull.resolve(this);
			return;
		}
		this.#emit({
			type: "frame",
			frame: new FakeVideoFrame(this.#timestamp) as unknown as VideoFrame,
			// biome-ignore lint/style/noRestrictedGlobals: the worker uses the realm's actual time origin.
			at: performance.timeOrigin + this.#at + this.#frames * arrivalStep,
		});
		this.#timestamp += advance;
		this.#frames += 1;
	}

	finish() {
		this.started?.stop();
		this.#emit({ type: "done" });
	}

	// Move the later arrivals by `ms`.
	shift(ms: number): void {
		this.#at += ms;
	}

	deliver(frame: FakeVideoFrame): void {
		const data: FromWorker = { type: "frame", frame: frame as unknown as VideoFrame, at: 0 };
		this.onmessage?.(new MessageEvent("message", { data }));
	}

	terminate(): void {
		this.terminated = true;
	}

	#emit(msg: FromWorker): void {
		queueMicrotask(() => this.onmessage?.({ data: msg } as MessageEvent<FromWorker>));
	}
}

// Doubles as the global VideoFrame, whose (frame, init) overload is how the rewrite stage restamps
// a frame without copying its pixels.
class FakeVideoFrame {
	readonly timestamp: number;
	closed = false;

	constructor(source: number | FakeVideoFrame, init?: { timestamp: number }) {
		this.timestamp = init ? init.timestamp : (source as number);
	}

	close(): void {
		this.closed = true;
	}
}

class FakeTrack extends EventTarget {
	readyState: MediaStreamTrackState = "live";
	enabled = true;
	stopped = false;
	clones = 0;

	clone(): FakeTrack {
		this.clones += 1;
		return new FakeTrack();
	}

	stop(): void {
		this.stopped = true;
		this.readyState = "ended";
	}
}

// The capture worker is imported through a `?worklet` URL, which the bun test loader can't resolve.
mock.module("./capture-worker.ts?worklet", () => ({ default: async () => "blob:fake-worker" }));

Object.defineProperty(globalThis, "VideoFrame", { configurable: true, writable: true, value: FakeVideoFrame });
Object.defineProperty(globalThis, "Worker", { configurable: true, writable: true, value: FakeWorker });

const { TrackProcessor, workerSupported } = await import("./processor.ts");
const { assets } = await import("../assets.ts");

// A reader that can finish even after cancel, so a late native frame can't hide behind the
// behavior of a JS ReadableStream (which would resolve that read with done immediately).
function nativeCamera() {
	const log: string[] = [];
	const track = new FakeTrack();
	const clone = new FakeTrack();
	track.clone = () => clone;
	clone.stop = () => {
		log.push("stop");
		clone.readyState = "ended";
	};
	const next = Promise.withResolvers<{ value?: FakeVideoFrame }>();
	const reading = Promise.withResolvers<void>();
	const cancel = mock(async () => {
		log.push("cancel");
	});
	const globals = stubGlobals({
		MediaStreamTrackProcessor: class {
			constructor({ track }: { track: FakeTrack }) {
				expect(track).toBe(clone);
			}
			readonly readable = {
				getReader: () => ({
					read() {
						log.push(clone.enabled ? "enabled" : "disabled");
						reading.resolve();
						return next.promise;
					},
					cancel,
				}),
			};
		},
	});
	onTestFinished(() => globals[Symbol.dispose]());
	const frame = new FakeVideoFrame(0);
	frame.close = () => log.push("close");
	const open = () => TrackProcessor(track as unknown as Parameters<typeof TrackProcessor>[0]).getReader();
	return { log, track, clone, next, reading: reading.promise, cancel, frame, open };
}

test.each(["cancel", "stop", "ended"])(
	"native %s closes the in-flight frame before cancelling and stopping",
	async (action) => {
		const { log, track, next, reading, frame, open } = nativeCamera();
		const reader = open();
		const pending = reader.read();
		await reading;
		if (action !== "cancel") track.stop();
		if (action === "ended") track.dispatchEvent(new Event("ended"));
		const cancelled = action === "cancel" ? reader.cancel() : undefined;
		expect(log).toEqual(["enabled"]);
		next.resolve({ value: frame });
		await cancelled;
		expect((await pending).done).toBe(true);
		expect(log).toEqual(["enabled", "close", "cancel", "stop"]);
		expect(getEventListeners(track, "ended")).toHaveLength(0);
	},
);

test("a wedged camera releases its clone at the deadline and closes a late frame", async () => {
	const { log, next, reading, frame, open } = nativeCamera();
	const reader = open();
	const pending = reader.read();
	await reading;
	const cancelled = reader.cancel();
	await clock.advance(Duration.millis(149));
	expect(log).toEqual(["enabled"]);
	await clock.advance(Duration.millis(1));
	await cancelled;
	expect((await pending).done).toBe(true);
	expect(log).toEqual(["enabled", "cancel", "stop"]);
	next.resolve({ value: frame });
	await next.promise;
	expect(log).toEqual(["enabled", "cancel", "stop", "close"]);
});

test("caller mute is mirrored before reading, and EOF awaits cancellation before stopping", async () => {
	const { track, log, next, cancel, reading, open } = nativeCamera();
	const cancelling = Promise.withResolvers<void>();
	const finish = Promise.withResolvers<void>();
	cancel.mockImplementation(() => {
		cancelling.resolve();
		return finish.promise;
	});
	const reader = open();
	track.enabled = false;
	const pending = reader.read();
	await reading;
	next.resolve({});
	await cancelling.promise;
	expect(log).toEqual(["disabled"]);
	finish.resolve();
	expect((await pending).done).toBe(true);
	expect(log).toEqual(["disabled", "stop"]);
	expect(track.stopped).toBe(false);
});

test("a failed read releases the clone even when cancel rejects", async () => {
	const { log, next, cancel, reading, open } = nativeCamera();
	const failure = new Error("device lost");
	cancel.mockRejectedValue(failure);
	const pending = open().read();
	await reading;
	next.reject(failure);
	await expect(pending).rejects.toBe(failure);
	expect(log).toEqual(["enabled", "stop"]);
});

test("an already stopped track ends without cloning, and stopping between reads skips the next read", async () => {
	const { track, clone, log, open } = nativeCamera();
	const reader = open();
	track.stop();
	expect((await reader.read()).done).toBe(true);
	expect(clone.readyState).toBe("ended");
	expect(log).toEqual(["cancel", "stop"]);
	track.clone = () => {
		throw new Error("cloned an ended track");
	};
	expect((await open().read()).done).toBe(true);
});

test("the worker drains its transferred track before acknowledging stop", async () => {
	const { log, clone, next, frame, reading } = nativeCamera();
	let send!: (event: { data: ToWorker }) => void;
	const done = Promise.withResolvers<void>();
	using _worker = stubGlobals({
		self: {
			addEventListener(_type: string, handle: typeof send) {
				send = handle;
			},
			postMessage(msg: FromWorker) {
				log.push(msg.type);
				if (msg.type === "done") done.resolve();
			},
		},
	});
	await import("./capture-worker.ts");
	send({ data: { type: "start", track: clone as unknown as MediaStreamTrack } });
	send({ data: { type: "pull", enabled: false } });
	await reading;
	send({ data: { type: "enabled", enabled: true } });
	expect(clone.enabled).toBe(true);
	send({ data: { type: "stop" } });
	expect(log).toEqual(["ready", "disabled"]);
	next.resolve({ value: frame });
	await done.promise;
	expect(log).toEqual(["ready", "disabled", "close", "cancel", "stop", "done"]);
});

test("captures through the worker, transferring a clone", async () => {
	supported = true;
	advance = 1000;
	arrivalStep = 0;
	spawned.length = 0;

	// Bracket the whole call, which spawns the worker.
	const before = MediaClock.now().asMicros();

	const track = new FakeTrack();
	const stream = TrackProcessor(track as unknown as Parameters<typeof TrackProcessor>[0]);
	const reader = stream.getReader();
	// Opening the worker retains the device without asking it for a frame.
	for (let i = 0; i < 20; i++) await Promise.resolve();
	expect(spawned[0].pulls).toBe(0);

	const first = await reader.read();
	const second = await reader.read();
	const after = MediaClock.now().asMicros();
	for (let i = 0; i < 20; i++) await Promise.resolve();
	expect(spawned[0].pulls).toBe(2);

	expect(spawned).toHaveLength(1);
	const worker = spawned[0];

	// The caller keeps its own track (for the preview, settings and stop), so the worker gets a clone.
	expect(track.clones).toBe(1);
	expect(track.stopped).toBe(false);
	expect(worker.started).toBeDefined();
	expect(worker.started).not.toBe(track);

	// The camera's epoch is dropped: the first frame lands on the media clock reading the worker took
	// when it read the frame, which is bounded by our own two readings.
	expect(first.value?.timestamp).toBeGreaterThanOrEqual(before);
	expect(first.value?.timestamp).toBeLessThanOrEqual(after);

	// Everything after the first keeps its original spacing.
	expect((second.value?.timestamp ?? 0) - (first.value?.timestamp ?? 0)).toBe(1000);

	await reader.cancel();
	expect(worker.terminated).toBe(true);
});

test.each(["ack", "timeout"])("worker cancellation closes late frames and waits for %s", async (action) => {
	supported = true;
	holdPull = Promise.withResolvers<FakeWorker>();
	onTestFinished(() => {
		holdPull = undefined;
	});
	spawned.length = 0;
	const reader = TrackProcessor(new FakeTrack() as unknown as Parameters<typeof TrackProcessor>[0]).getReader();
	const pending = reader.read();
	const worker = await holdPull.promise;
	worker.holdStop = true;
	const cancelled = reader.cancel();
	await worker.stop.promise;
	expect(worker.terminated).toBe(false);
	const crossing = new FakeVideoFrame(0);
	worker.deliver(crossing);
	await clock.advance(Duration.millis(299));
	expect(crossing.closed).toBe(true);
	expect(worker.terminated).toBe(false);
	if (action === "ack") worker.finish();
	else await clock.advance(Duration.millis(1));
	await cancelled;
	const frame = new FakeVideoFrame(0);
	worker.deliver(frame);
	expect(frame.closed).toBe(true);
	expect((await pending).done).toBe(true);
	expect(worker.terminated).toBe(true);
	expect(worker.onerror).toBeNull();
	expect(worker.onmessageerror).toBeNull();
});

test("drains queued frames when the worker is closed repeatedly", async () => {
	supported = true;
	spawned.length = 0;
	const reader = TrackProcessor(new FakeTrack() as unknown as Parameters<typeof TrackProcessor>[0]).getReader();
	const first = await reader.read();
	first.value?.close();
	const queued = new FakeVideoFrame(0);
	spawned[0].deliver(queued);
	await reader.cancel();
	await reader.cancel();
	expect(queued.closed).toBe(true);
});

test("falls back when the worker has no MediaStreamTrackProcessor", async () => {
	supported = false;
	advance = 1000;
	arrivalStep = 0;
	spawned.length = 0;

	const track = new FakeTrack();
	const stream = TrackProcessor(track as unknown as Parameters<typeof TrackProcessor>[0]);
	const reader = stream.getReader();

	// The fallback needs a <video> element, which bun doesn't have: it fails rather than hanging,
	// which is enough to show we didn't take the worker path.
	await expect(reader.read()).rejects.toThrow();

	expect(spawned).toHaveLength(1);
	expect(spawned[0].terminated).toBe(true);

	// Nothing was handed over, so the caller's track is untouched.
	expect(track.clones).toBe(0);
	expect(track.stopped).toBe(false);
});

test("falls back to arrival time when the source clock is stuck", async () => {
	supported = true;
	// WebKit reports 0 for every frame off a canvas capture track, which the file source uses there.
	advance = 0;
	arrivalStep = 10;
	spawned.length = 0;

	const track = new FakeTrack();
	const stream = TrackProcessor(track as unknown as Parameters<typeof TrackProcessor>[0]);
	const reader = stream.getReader();

	const first = await reader.read();
	const second = await reader.read();
	const third = await reader.read();

	// Without the fallback all three would land on the same instant, and the encoder would see a
	// stream of frames that never advances. Arrivals are 10ms apart, so the deltas are exact.
	expect(Number.isInteger(first.value?.timestamp)).toBe(true);
	expect((second.value?.timestamp ?? 0) - (first.value?.timestamp ?? 0)).toBe(10_000);
	expect((third.value?.timestamp ?? 0) - (second.value?.timestamp ?? 0)).toBe(10_000);

	await reader.cancel();
});

test("a late first frame does not hold the rest late", async () => {
	supported = true;
	advance = 33_000;
	arrivalStep = 33;
	spawned.length = 0;
	const reader = TrackProcessor(new FakeTrack() as unknown as Parameters<typeof TrackProcessor>[0]).getReader();
	const stamps: number[] = [];
	const origin = MediaClock.now().asMicros();
	for (let i = 0; i < 5; i++) {
		// The first frame waited 20 ms for the page, and only the first.
		if (i === 1) spawned[0].shift(-20);
		const { value } = await reader.read();
		stamps.push((value?.timestamp ?? Number.NaN) - origin);
	}
	expect(stamps).toEqual([0, 33_000, 46_000, 79_000, 112_000]);
	await reader.cancel();
});

test("frames fed ahead of time keep their spacing", async () => {
	supported = true;
	advance = 33_000;
	arrivalStep = 1;
	spawned.length = 0;
	const reader = TrackProcessor(new FakeTrack() as unknown as Parameters<typeof TrackProcessor>[0]).getReader();
	const stamps: number[] = [];
	for (let i = 0; i < 4; i++) stamps.push((await reader.read()).value?.timestamp ?? Number.NaN);
	expect(stamps.map((stamp) => stamp - stamps[0])).toEqual([0, 33_000, 66_000, 99_000]);
	await reader.cancel();
});

test("probes support again after assets() switches to hosted files", async () => {
	spawned.length = 0;

	// A strict CSP refuses the blob: worker, so the first probe fails, and the result is cached.
	supported = false;
	expect(await workerSupported()).toBe(false);
	expect(await workerSupported()).toBe(false);
	expect(spawned).toHaveLength(1);

	// The hosted file loads, so a probe cached from the blob: attempt would be wrong.
	Object.defineProperty(globalThis, "document", {
		configurable: true,
		writable: true,
		value: { baseURI: "https://example.com/" },
	});
	assets("/moq/");
	supported = true;
	expect(await workerSupported()).toBe(true);
	expect(spawned).toHaveLength(2);
});

test("fails loud when the hosted capture worker doesn't load", async () => {
	spawned.length = 0;
	supported = true;
	loadFails = true;

	// Still hosted from the previous test, so a missing file is a broken deploy, not a reason to
	// quietly fall back to the <video> pipeline.
	assets("/missing/");
	await expect(workerSupported()).rejects.toThrow("hosted capture worker");

	const track = new FakeTrack();
	const stream = TrackProcessor(track as unknown as Parameters<typeof TrackProcessor>[0]);
	await expect(stream.getReader().read()).rejects.toThrow("hosted capture worker");

	expect(spawned).toHaveLength(2);
	expect(spawned.every((worker) => worker.terminated)).toBe(true);
	loadFails = false;
});

// Hold playback and the next frame independently, as a disconnected camera can stall either.
class FakeVideo extends EventTarget {
	srcObject: MediaStream | null = null;
	readonly started = Promise.withResolvers<void>();
	readonly playing = Promise.withResolvers<void>();
	readonly requested = Promise.withResolvers<VideoFrameRequestCallback>();
	onloadedmetadata: (() => void) | null = null;
	cancelVideoFrameCallback = mock((_id: number) => {});

	play() {
		this.started.resolve();
		return this.playing.promise;
	}

	requestVideoFrameCallback(callback: VideoFrameRequestCallback) {
		this.requested.resolve(callback);
		return 0;
	}
}

function fallback(readyState: MediaStreamTrackState = "live") {
	supported = false;
	const track = Object.assign(new EventTarget(), { readyState });
	const video = new FakeVideo();
	const document = Object.getOwnPropertyDescriptor(globalThis, "document");
	const mediaStream = Object.getOwnPropertyDescriptor(globalThis, "MediaStream");
	Object.defineProperty(globalThis, "document", { configurable: true, value: { createElement: () => video } });
	Object.defineProperty(globalThis, "MediaStream", { configurable: true, value: class {} });
	const reader = TrackProcessor(track as unknown as Parameters<typeof TrackProcessor>[0]).getReader();
	onTestFinished(() => {
		if (document) Object.defineProperty(globalThis, "document", document);
		else Reflect.deleteProperty(globalThis, "document");
		if (mediaStream) Object.defineProperty(globalThis, "MediaStream", mediaStream);
		else Reflect.deleteProperty(globalThis, "MediaStream");
	});
	return { track, video, reader };
}

test("the fallback skips playback for an already ended track", async () => {
	const { video, reader } = fallback("ended");
	expect((await reader.read()).done).toBe(true);
	expect(video.srcObject).toBeNull();
});

for (const stage of ["startup", "frame"]) {
	test.each(["end", "cancel", "error"])(`fallback %s releases the video during ${stage}`, async (action) => {
		const { track, video, reader } = fallback();
		const pending = reader.read();
		await video.started.promise;
		if (stage === "frame") {
			video.onloadedmetadata?.();
			video.playing.resolve();
			await video.requested.promise;
		}
		expect(video.srcObject).not.toBeNull();
		if (action === "cancel") await reader.cancel();
		else if (action === "error") video.dispatchEvent(new Event("error"));
		else {
			track.readyState = "ended";
			track.dispatchEvent(new Event("ended"));
		}
		expect(video.srcObject).toBeNull();
		expect(video.onloadedmetadata).toBeNull();
		expect(getEventListeners(track, "ended")).toHaveLength(0);
		expect(getEventListeners(video, "error")).toHaveLength(0);
		if (stage === "frame") expect(video.cancelVideoFrameCallback).toHaveBeenCalledWith(0);
		expect((await pending).done).toBe(true);
	});
}

test("a track stopped without an event between pulls ends the fallback", async () => {
	const { track, video, reader } = fallback();
	const first = reader.read();
	await video.started.promise;
	video.onloadedmetadata?.();
	video.playing.resolve();
	const callback = await video.requested.promise;
	callback(1, {} as VideoFrameCallbackMetadata);
	const { value } = await first;
	expect(value).toBeDefined();
	value?.close();

	track.readyState = "ended";
	expect((await reader.read()).done).toBe(true);
	expect(video.srcObject).toBeNull();
});

test("a playback rejection fails the fallback and detaches the track", async () => {
	const { track, video, reader } = fallback();
	const first = reader.read();
	await video.started.promise;
	const error = new Error("playback denied");
	video.playing.reject(error);
	await expect(first).rejects.toBe(error);
	expect(video.srcObject).toBeNull();
	expect(getEventListeners(track, "ended")).toHaveLength(0);
});

test("a Firefox frame construction failure detaches the fallback video", async () => {
	const previous = Object.getOwnPropertyDescriptor(globalThis, "VideoFrame");
	const failure = new Error("frame construction failed");
	Object.defineProperty(globalThis, "VideoFrame", {
		configurable: true,
		value: class {
			constructor() {
				throw failure;
			}
		},
	});
	try {
		const { video, reader } = fallback();
		const pending = reader.read();
		await video.started.promise;
		video.onloadedmetadata?.();
		video.playing.resolve();
		const callback = await video.requested.promise;
		callback(1, {} as VideoFrameCallbackMetadata);
		await expect(pending).rejects.toBe(failure);
		expect(video.srcObject).toBeNull();
		expect(getEventListeners(video, "error")).toHaveLength(0);
	} finally {
		if (previous) Object.defineProperty(globalThis, "VideoFrame", previous);
		else Reflect.deleteProperty(globalThis, "VideoFrame");
	}
});
