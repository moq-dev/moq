import { type Effect, type Getter, Signal } from "@moq/signals";
import type { Fanout } from "./fanout.ts";

/**
 * Keep the latest video frame for synchronous drawing, following capture source changes.
 *
 * The getter borrows the frame. Don't close it or keep it across an await. Clone it first
 * if you need to retain it. Replacement, stream end and effect teardown close the held frame.
 * An open stream keeps its last picture through pauses and disconnects.
 */
export function latestFrame(
	effect: Effect,
	frames: Fanout<VideoFrame> | Getter<Fanout<VideoFrame> | undefined>,
): Getter<VideoFrame | undefined> {
	const latest = new Signal<VideoFrame | undefined>(undefined);
	if ("peek" in frames) {
		effect.run((inner) => {
			const source = inner.get(frames);
			if (source) holdLatest(inner, source, latest);
		});
	} else {
		holdLatest(effect, frames, latest);
	}
	return latest;
}

/** Write directly into a preview's frame signal so it never trails a closed frame. */
export function holdLatest(effect: Effect, frames: Fanout<VideoFrame>, latest: Signal<VideoFrame | undefined>): void {
	const reader = frames.subscribe(effect, 1).getReader();
	const clear = () => {
		latest.peek()?.close();
		latest.set(undefined);
	};
	effect.cleanup(() => {
		clear();
		// A custom source may still have a read pending. The pump observes any stream error.
		reader.cancel().catch(() => {});
	});
	effect.spawn(async () => {
		try {
			for (;;) {
				// Racing abort against read would lose ownership of an already delivered frame.
				const { value, done } = await reader.read();
				if (done) return;
				if (effect.abort.aborted) {
					value.close();
					return;
				}
				latest.peek()?.close();
				latest.set(value);
			}
		} finally {
			reader.releaseLock();
			clear();
		}
	});
}
