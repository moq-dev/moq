import { Duration, Instant, now, timeout } from "@moq/clock";
import type { Signal } from "@moq/signals";
import { hosted } from "../assets.ts";
import * as MediaClock from "../media-clock.ts";
import type { FromWorker, ToWorker } from "./capture-worker.ts";
// A blob: URL, or a hosted file when assets() is set; see vite-plugin-worklet.
import CaptureWorker from "./capture-worker.ts?worklet";
import { DRAIN, NativeReader } from "./native.ts";
import { epochs, type StreamTrack } from "./types.ts";

/**
 * Turns a camera track into a stream of frames, using the best pipeline the engine has.
 *
 * Timestamps are rewritten onto our wall clock so audio and video share one epoch, and so they stay
 * consistent when the source changes or the encoder reloads.
 * Native processors read a private clone so that stopping the original cannot interrupt frame
 * delivery. In Chromium, applyConstraints() on the original doesn't update an existing clone.
 */
export function TrackProcessor(track: StreamTrack, enabled?: Signal<boolean>): ReadableStream<VideoFrame> {
	if (track.readyState === "ended") return new ReadableStream({ start: (controller) => controller.close() });

	// Chrome exposes MediaStreamTrackProcessor on the window, so use it directly.
	if ("MediaStreamTrackProcessor" in self) {
		const input = new NativeReader(track.clone());
		return rewrite(
			track,
			enabled,
			(value) => {
				input.enabled = value;
			},
			async (enabled) => {
				const frame = await input.read(enabled);
				return frame && { frame, at: now() };
			},
			(reason) => input.stop(reason),
		);
	}

	// Safari exposes it only inside a dedicated worker, which means spawning one to find out; Firefox
	// (157) has none and falls back to a <video>. Defer the choice to the first pull instead of making
	// every caller await it.
	return deferred(async () => (await workerProcessor(track, enabled)) ?? videoProcessor(track));
}

// Cached so repeated support checks don't each spawn a worker. Keyed on the assets base, because a
// blob: worker refused by the CSP says nothing about the hosted file that assets() switches to.
let probe: { base: URL | undefined; supported: Promise<boolean> } | undefined;

/** Whether this engine can capture via a native MediaStreamTrackProcessor in a worker. */
export async function workerSupported(): Promise<boolean> {
	const base = hosted.url;
	if (probe === undefined || probe.base !== base) {
		const supported = spawn().then((worker) => {
			worker?.close();
			return worker !== undefined;
		});
		probe = { base, supported };
	}

	return probe.supported;
}

// How long after the first frame a prompter one may still move the anchor, in source microseconds.
const STARTUP = 1_000_000;

// Maps capture timestamps onto the media clock so audio and video share one epoch. The promptest frame
// of the first second pins the two clocks together; the rest keep their spacing, plus however far the media clock has
// slewed off the installed clock since, which the source's timestamps also run on.
class Epoch {
	// The source timestamp we anchored on, and the installed clock at that moment in microseconds.
	#base?: number;
	#zero = 0;

	// The last frame's stamp, source timestamp, and arrival on the installed clock.
	#last?: { stamp: number; source: number; instant: number };

	// Whether the source clock is stuck, decided on the second frame.
	#stuck?: boolean;

	// `at` is when the frame arrived on the installed clock, measured as close to capture as possible:
	// whatever delay sits between capture and the anchor becomes an audio/video offset.
	stamp(frame: VideoFrame, at: Instant): VideoFrame {
		const instant = at.since(Instant.ZERO).asMicros();
		const arrived = MediaClock.capture(at).asMicros();

		const last = this.#last;
		const reset = last && frame.timestamp < last.source;
		if (this.#base === undefined || reset) {
			this.#base = frame.timestamp;
			// A restarted camera has a fresh origin even when it keeps the same track.
			// Preserve its spacing if the old source ran ahead of the media clock.
			this.#zero = instant + (reset ? Math.max(0, last.stamp + 1 - arrived) : 0);
			this.#stuck = undefined;
		} else if (this.#stuck === undefined) {
			// WebKit stamps every frame off a canvas capture track with 0, which would collapse the
			// whole stream onto one instant. One frame is enough to tell: a real capture clock always
			// advances, so anything that hasn't moved by now never will.
			this.#stuck = frame.timestamp === this.#base;
		}

		// No camera's frame arrives before it was captured, so one ahead of its stamp shows the page was
		// busy when it read the anchor. A page can feed frames ahead of time, though: those come faster
		// than they play, and keep their spacing.
		if (last && !reset && arrived > last.stamp && frame.timestamp - this.#base < STARTUP) {
			const paced = instant - last.instant >= (frame.timestamp - last.source) / 2;
			if (paced) this.#zero = Math.min(this.#zero, instant - (frame.timestamp - this.#base));
		}

		// A stuck source leaves arrival time as the only clock we have, which is what the <video>
		// fallback uses anyway.
		// Whole microseconds, like the integer a VideoFrame stores: the float error in the clock
		// arithmetic would otherwise land a frame a hair under its mark, which a browser truncates a
		// whole microsecond early.
		const timestamp = Math.round(
			this.#stuck ? arrived : frame.timestamp - this.#base + this.#zero + (arrived - instant),
		);

		this.#last = { stamp: timestamp, source: frame.timestamp, instant };
		const result = new VideoFrame(frame, { timestamp });
		if (reset) epochs.set(result, {});
		return result;
	}
}

// Follow the caller's track on both native paths. A device loss fires "ended", but stop()
// doesn't, so also check on both sides of the read.
function rewrite(
	track: StreamTrack,
	sampled: Signal<boolean> | undefined,
	setEnabled: (enabled: boolean) => void,
	read: (enabled: boolean) => Promise<{ frame: VideoFrame; at: Instant } | undefined>,
	release: (reason?: unknown) => Promise<void>,
): ReadableStream<VideoFrame> {
	const epoch = new Epoch();
	// Capture also samples enabled at repeat deadlines, when a still picture leaves us
	// blocked in read(). Keep the sample current on pulls so its next change is visible.
	const dispose = sampled?.subscribe(setEnabled);
	let stopping: Promise<void> | undefined;
	let cancelled = false;
	let end: () => void;
	const stop = (reason?: unknown) => {
		dispose?.();
		track.removeEventListener("ended", end);
		stopping ??= release(reason);
		return stopping;
	};
	const ended = () => track.readyState === "ended";
	return new ReadableStream<VideoFrame>(
		{
			start(controller) {
				end = () => {
					void stop().then(() => {
						if (!cancelled) controller.close();
					});
				};
				track.addEventListener("ended", end);
				if (ended()) end();
			},
			async pull(controller) {
				if (stopping !== undefined) return stopping;
				if (ended()) return end();
				try {
					for (;;) {
						const enabled = track.enabled;
						if (sampled && sampled.peek() !== enabled) sampled.set(enabled);
						const result = await read(enabled);
						if (stopping !== undefined || ended() || !result) {
							result?.frame.close();
							if (stopping === undefined) end();
							return;
						}
						try {
							// If muted mid-read, discard the last unmuted frame and read again disabled.
							if (enabled && !track.enabled) continue;
							controller.enqueue(epoch.stamp(result.frame, result.at));
							return;
						} finally {
							result.frame.close();
						}
					}
				} catch (error) {
					if (stopping !== undefined) return;
					await stop(error);
					throw error;
				}
			},
			cancel(reason) {
				cancelled = true;
				return stop(reason);
			},
		},
		{ highWaterMark: 0 },
	);
}

// Runs the native MediaStreamTrackProcessor in a worker, returning undefined if the engine doesn't
// have one (or won't transfer the track), in which case the caller falls back.
async function workerProcessor(
	source: StreamTrack,
	enabled?: Signal<boolean>,
): Promise<ReadableStream<VideoFrame> | undefined> {
	const worker = await spawn();
	if (!worker) return undefined;

	// Transfer a clone: the caller keeps its own handle for the preview, settings, and stop().
	if (source.readyState === "ended") {
		worker.close();
		return new ReadableStream({ start: (controller) => controller.close() });
	}
	const track = source.clone();

	try {
		worker.post({ type: "start", track });
	} catch (err) {
		// Nothing was detached, so the clone is still ours to release.
		console.warn("moq-publish: MediaStreamTrack is not transferable", err);
		track.stop();
		worker.close();
		return undefined;
	}

	return rewrite(
		source,
		enabled,
		(enabled) => worker.post({ type: "enabled", enabled }),
		async (enabled) => {
			worker.post({ type: "pull", enabled });
			const msg = await worker.next();
			if (msg.type === "done") return;
			if (msg.type !== "frame")
				throw new Error(msg.type === "error" ? msg.message : `unexpected message: ${msg.type}`);
			// Anchor on when the worker read the frame. Its Unix-anchored time origin translates
			// the arrival onto the host clock even when the main thread was busy.
			// biome-ignore lint/style/noRestrictedGlobals: a cross-realm origin, not a clock read.
			const at = Duration.millis(Math.max(msg.at - performance.timeOrigin, 0));
			return { frame: msg.frame, at: Instant.ZERO.saturatingAdd(at) };
		},
		async () => {
			try {
				worker.post({ type: "stop" });
				// Allow the worker its own drain deadline plus a round trip on busy event loops.
				await timeout(DRAIN.mul(2), worker.stopped).catch(() => {});
			} finally {
				worker.close();
			}
		},
	);
}

// A live capture worker, one request in flight at a time.
type Handle = {
	post(msg: ToWorker): void;
	next(): Promise<FromWorker>;
	stopped: Promise<void>;
	close(): void;
};

// Starts a capture worker and waits for its support report, returning undefined when the engine has
// no MediaStreamTrackProcessor in a worker either, and throwing when a hosted file fails to load.
async function spawn(): Promise<Handle | undefined> {
	const base = hosted.url;
	let worker: Handle;

	try {
		worker = handle(new Worker(await CaptureWorker(base)));
	} catch (err) {
		// A strict CSP can refuse blob: workers, so treat it like an engine without the API. A hosted
		// file that fails to load reports through onerror instead.
		console.warn("moq-publish: failed to start the capture worker", err);
		return undefined;
	}

	const ready = await worker.next();
	if (ready.type === "error" && base) {
		// The page opted into hosted files, so a load failure is a broken deploy, not a missing API.
		worker.close();
		throw new Error(`moq-publish: failed to load the hosted capture worker from ${base}: ${ready.message}`);
	}
	if (ready.type !== "ready" || !ready.supported) {
		worker.close();
		return undefined;
	}

	return worker;
}

function handle(worker: Worker): Handle {
	const stopped = Promise.withResolvers<void>();
	// Messages can arrive before anybody asks for them (the initial "ready", or an error), so queue
	// them rather than dropping them on the floor.
	const queue: FromWorker[] = [];
	let waiting: ((msg: FromWorker) => void) | undefined;
	let closed = false;

	const push = (msg: FromWorker) => {
		if (msg.type === "done" || msg.type === "error") stopped.resolve();
		// A transferred frame may already be in flight when terminate() runs.
		if (closed) {
			if (msg.type === "frame") msg.frame.close();
			return;
		}
		const resolve = waiting;
		waiting = undefined;

		if (resolve) resolve(msg);
		else queue.push(msg);
	};

	worker.onmessage = (event: MessageEvent<FromWorker>) => push(event.data);
	worker.onerror = (event: ErrorEvent) => push({ type: "error", message: event.message });
	worker.onmessageerror = () => push({ type: "error", message: "failed to deserialize message" });

	return {
		stopped: stopped.promise,
		post: (msg) => {
			// The DOM lib omits transferable tracks on browsers with worker capture.
			const capture = worker as Worker & { postMessage(message: ToWorker, transfer: MediaStreamTrack[]): void };
			capture.postMessage(msg, msg.type === "start" ? [msg.track] : []);
		},
		// One request is in flight at a time (the stream serializes pulls), so a single slot is enough.
		next: () => {
			const msg = queue.shift();
			if (msg) return Promise.resolve(msg);
			return new Promise<FromWorker>((resolve) => {
				waiting = resolve;
			});
		},
		close: () => {
			if (closed) return;
			closed = true;
			for (const msg of queue) if (msg.type === "frame") msg.frame.close();
			queue.length = 0;

			// Cancelling mid-pull leaves a next() waiting on a worker that will never answer, so
			// settle it rather than stranding the promise and its closure.
			waiting?.({ type: "error", message: "worker terminated" });
			waiting = undefined;
			worker.onerror = null;
			worker.onmessageerror = null;
			worker.terminate();
		},
	};
}

// The last resort: draw a <video> element into frames. It's gross and it stops producing (or worse,
// repeats the same picture) when the window isn't composited, so it's only for engines with no
// native MediaStreamTrackProcessor at all.
// Based on: https://jan-ivar.github.io/polyfills/mediastreamtrackprocessor.js
// Thanks Jan-Ivar
function videoProcessor(track: StreamTrack): ReadableStream<VideoFrame> {
	console.warn("Using MediaStreamTrackProcessor polyfill; performance might suffer.");

	const video = document.createElement("video");
	// Streams serialize start and pull. Teardown only ever has one pending operation to unblock.
	let interrupt: (() => void) | undefined;
	let closed = false;
	let end: () => void;
	const cleanup = () => {
		if (closed) return;
		closed = true;
		track.removeEventListener("ended", end);
		video.removeEventListener("error", end);
		video.onloadedmetadata = null;
		interrupt?.();
		interrupt = undefined;
		video.srcObject = null;
	};

	return new ReadableStream<VideoFrame>(
		{
			async start(controller) {
				if (track.readyState === "ended") {
					try {
						controller.close();
					} catch {}
					return;
				}
				// Autoplay policies refuse play() on an unmuted element without a user gesture, even one
				// with no audio track, so mute it: it carries the video track alone. Inline keeps iOS from
				// taking it fullscreen.
				video.muted = true;
				video.playsInline = true;
				video.srcObject = new MediaStream([track]);
				end = () => {
					cleanup();
					try {
						controller.close();
					} catch {}
				};
				track.addEventListener("ended", end);
				video.addEventListener("error", end);

				// Detaching the video can reject play() or leave it pending. Either way, an
				// ended track must complete startup without waiting for playback or metadata.
				const ready = Promise.withResolvers<void>();
				interrupt = ready.resolve;
				try {
					const metadata = new Promise<void>((resolve) => {
						video.onloadedmetadata = () => resolve();
					});
					Promise.all([video.play(), metadata]).then(() => ready.resolve(), ready.reject);
					await ready.promise;
				} catch (error) {
					cleanup();
					throw error;
				}
				video.onloadedmetadata = null;
				interrupt = undefined;
			},
			async pull(controller) {
				if (track.readyState === "ended") return end();
				// requestVideoFrameCallback fires once per frame the camera actually delivers, so we
				// sample its true cadence rather than racing a wall clock: Safari and Firefox clamp
				// performance.now() to whole milliseconds, which can't express a 33.333ms period.
				await new Promise<void>((resolve) => {
					const handle = video.requestVideoFrameCallback((now, metadata) => {
						if (!interrupt) return;
						interrupt = undefined;
						// captureTime is the frame's capture instant; both it and now are DOM timestamps,
						// which the host clock shares, so they map onto the media clock audio uses too.
						const at = Instant.ZERO.saturatingAdd(
							Duration.millis(Math.max(metadata.captureTime ?? now, 0)),
						);
						let frame: VideoFrame | undefined;
						try {
							frame = new VideoFrame(video, { timestamp: Math.round(MediaClock.capture(at).asMicros()) });
							controller.enqueue(frame);
						} catch (error) {
							cleanup();
							frame?.close();
							try {
								controller.error(error);
							} catch {}
						}
						resolve();
					});
					interrupt = () => {
						video.cancelVideoFrameCallback(handle);
						resolve();
					};
				});
			},
			cancel: cleanup,
		},
		{ highWaterMark: 0 },
	);
}

// Wraps a stream that can only be built asynchronously, without making the caller await it.
function deferred(open: () => Promise<ReadableStream<VideoFrame>>): ReadableStream<VideoFrame> {
	let reader: ReadableStreamDefaultReader<VideoFrame> | undefined;
	let cancelled = false;

	return new ReadableStream<VideoFrame>(
		{
			// Nothing is pulled until this settles, so the source is always ready by the first pull.
			async start() {
				const stream = await open();

				// Cancelled while we were opening, so throw it away instead of reading from it.
				if (cancelled) {
					await stream.cancel();
					return;
				}

				reader = stream.getReader();
			},
			async pull(controller) {
				if (!reader) {
					controller.close();
					return;
				}

				const { value } = await reader.read();
				if (cancelled) value?.close();
				else if (!value) controller.close();
				else controller.enqueue(value);
			},
			async cancel(reason) {
				cancelled = true;
				await reader?.cancel(reason);
			},
		},
		{ highWaterMark: 0 },
	);
}
