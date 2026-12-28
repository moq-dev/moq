/** Real camera capture with independently attachable readers, including the element fallback. */
import { Duration, timeout, yieldNow } from "@moq/clock";
import * as Publish from "@moq/publish";
import { Effect } from "@moq/signals";

declare global {
	interface Window {
		captureIdle: Awaited<ReturnType<typeof open>>;
		reopenCamera: typeof reopenCamera;
	}
}

async function open() {
	const fallback = new URLSearchParams(location.search).has("element");
	if (fallback) {
		Reflect.deleteProperty(window, "MediaStreamTrackProcessor");
		// Explicitly exercise the element path, even on engines with worker capture.
		Object.defineProperty(window, "Worker", {
			value: class {
				constructor() {
					throw new Error("element control");
				}
			},
		});
	}
	let processed = 0;
	const Frame = window.VideoFrame;
	window.VideoFrame = new Proxy(Frame, {
		construct(target, args) {
			processed++;
			return Reflect.construct(target, args);
		},
	});
	const media = await navigator.mediaDevices.getUserMedia({
		video: { width: 1280, height: 720, frameRate: 30 },
	});
	const track = media.getVideoTracks()[0];
	const capture = new Publish.Video.Capture({ source: track as Publish.Video.StreamTrack });
	const readers = new Map<number, Effect>();
	let delivered = 0;
	let last = -Infinity;
	let failure: string | undefined;
	return {
		state: () => ({
			processed,
			delivered,
			last,
			failure,
			device: track.readyState,
			display: capture.out.display.peek(),
		}),
		attach(id: number) {
			if (readers.has(id)) throw new Error("reader already attached");
			const fanout = capture.out.frames.peek();
			if (!fanout) throw new Error("capture not ready");
			const effect = new Effect();
			readers.set(id, effect);
			const reader = fanout.subscribe(effect).getReader();
			effect.spawn(async () => {
				let previous = -Infinity;
				try {
					for (;;) {
						const { value } = await reader.read();
						if (!value) return;
						const timestamp = value.timestamp;
						value.close();
						if (timestamp < previous) throw new Error("capture timestamp went backwards");
						previous = timestamp;
						delivered++;
						last = timestamp;
					}
				} catch (error) {
					failure = String(error);
				}
			});
		},
		detach(id: number) {
			readers.get(id)?.close();
			readers.delete(id);
		},
		close() {
			for (const effect of readers.values()) effect.close();
			capture.close();
			track.stop();
		},
	};
}

// Reproduce #14628 on one page. Before Chromium 160, cancelling between the two tasks that
// deliver a camera frame leaks it inside Chromium. Three such frames can silence a live camera.
async function reopenCamera() {
	if (!("MediaStreamTrackProcessor" in window)) throw new Error("missing native capture");
	for (let cycle = 1; cycle <= 12; cycle++) {
		const camera = new Publish.Source.Camera();
		const effect = new Effect();
		let capture: Publish.Video.Capture | undefined;
		try {
			const track = (await camera.out.source.changed())?.video;
			if (!(track instanceof MediaStreamTrack)) throw new Error("missing camera track");
			capture = new Publish.Video.Capture({ source: track });
			const frames = await capture.out.frames.changed();
			if (!frames) throw new Error("missing capture");
			const reader = frames.subscribe(effect).getReader();
			// The issue's first-frame deadline, measured from a live track, excluding permission.
			const first = await timeout(Duration.secs(3), reader.read()).catch((cause) => {
				throw new Error(`cycle ${cycle}: no frame in 3 s, ${track.readyState}, muted=${track.muted}`, {
					cause,
				});
			});
			if (!first.value) throw new Error(`cycle ${cycle}: capture ended early`);
			first.value.close();

			// Let Capture ask for another frame. Keep the page busy past the fake camera's next
			// 50 ms frame, then yield one task to begin delivery before stopping the track.
			await yieldNow();
			const until = performance.now() + 70;
			while (performance.now() < until) {}
			await yieldNow();
		} finally {
			camera.close();
			capture?.close();
			effect.close();
		}
	}
}

if (new URLSearchParams(location.search).has("reopen")) window.reopenCamera = reopenCamera;
else window.captureIdle = await open();
