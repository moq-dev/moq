// Reads camera frames off a native MediaStreamTrackProcessor, which Safari (18+) exposes only inside
// a dedicated worker. Bundled by vite-plugin-worklet (`?worklet`).
//
// Frames are transferred back one at a time, each in response to a `pull`, so a busy main thread
// drops frames at the capture source instead of queueing them (and their GPU memory) in the message
// port. Timestamps are rewritten by the main thread: a worker's performance.now() has its own time
// origin, and audio and video have to share one epoch.
import { NativeReader } from "./native.ts";

/** A message from the main thread to the worker. */
export type ToWorker =
	// Hand over the track. It is transferred, so the worker owns it from here.
	| { type: "start"; track: MediaStreamTrack }
	// Ask for the next frame. Exactly one is in flight at a time.
	| { type: "pull"; enabled: boolean }
	// A still picture can leave the same pull pending across a mute or unmute.
	| { type: "enabled"; enabled: boolean }
	// Acknowledge with "done" once the reader and transferred track are released.
	| { type: "stop" };

/** A message from the worker back to the main thread. */
export type FromWorker =
	// Sent on load, before the track arrives, so the main thread can fall back without losing it.
	| { type: "ready"; supported: boolean }
	// The next captured frame, transferred. The main thread owns and closes it. `at` is when we read
	// it, as absolute milliseconds (timeOrigin + now) so the main thread can shift it onto its own
	// timebase: our performance.now() has a different time origin.
	| { type: "frame"; frame: VideoFrame; at: number }
	// The track ended; no more frames are coming.
	| { type: "done" }
	| { type: "error"; message: string };

// The slice of DedicatedWorkerGlobalScope we use; the DOM lib only types the window globals.
declare const self: {
	postMessage(message: FromWorker, transfer?: Transferable[]): void;
	addEventListener(type: "message", listener: (event: MessageEvent<ToWorker>) => void): void;
};

let reader: NativeReader | undefined;
let stopping = false;

self.addEventListener("message", (event) => {
	void handle(event.data);
});

// Transferring the track detaches the main thread's copy, so report support before it sends one.
self.postMessage({ type: "ready", supported: "MediaStreamTrackProcessor" in globalThis });

async function handle(msg: ToWorker): Promise<void> {
	try {
		switch (msg.type) {
			case "start":
				reader = new NativeReader(msg.track);
				return;
			case "enabled":
				if (reader && !stopping) reader.enabled = msg.enabled;
				return;
			case "pull": {
				if (!reader) throw new Error("not started");
				const frame = await reader.read(msg.enabled);
				if (stopping) {
					frame?.close();
					return;
				}
				if (frame) {
					// biome-ignore lint/style/noRestrictedGlobals: a Unix-anchored stamp the main thread maps onto its clock.
					const at = performance.timeOrigin + performance.now();
					try {
						self.postMessage({ type: "frame", frame, at }, [frame]);
					} catch (error) {
						frame.close();
						throw error;
					}
					return;
				}
				break;
			}
			case "stop":
				break;
		}
		if (stopping) return;
		stopping = true;
		await reader?.stop();
		self.postMessage({ type: "done" });
	} catch (err) {
		if (stopping) return;
		stopping = true;
		await reader?.stop(err);
		self.postMessage({ type: "error", message: `${err}` });
	}
}
