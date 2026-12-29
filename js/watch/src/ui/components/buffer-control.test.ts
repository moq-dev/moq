import { expect, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import { stubGlobals } from "@moq/common/test";
import { Effect, type Getter, Signal } from "@moq/signals";
import type MoqWatch from "../../element.ts";
import type { BufferedRanges, TimelineState } from "../../index.ts";
import { bufferControl } from "./buffer-control.ts";
import { delayControls, fakeDocument } from "./fake-dom.test-util.ts";

const STALLED = "#f87171";
const PLAYING = "#4ade80";

for (const [video, audio] of [
	[true, false],
	[false, true],
]) {
	test(`a stall in ${video ? "video" : "audio"} reddens only its own bar`, () => {
		const track = (stalled: boolean): { out: { stalled: Getter<boolean>; buffered: Getter<BufferedRanges> } } => ({
			out: {
				stalled: new Signal(stalled),
				buffered: new Signal([{ start: Duration.ZERO, end: Duration.millis(1000) }]),
			},
		});
		const delay: Getter<Duration> = new Signal(Duration.millis(100));
		const timeline: Getter<TimelineState> = new Signal({ kind: "none" });
		const watch = {
			sync: { now: () => Duration.ZERO, out: { delay, timeline } },
			video: track(video),
			audio: track(audio),
		} as MoqWatch;

		const document = fakeDocument();
		const frames: (() => void)[] = [];
		using _globals = stubGlobals({
			document,
			window: { devicePixelRatio: 1 },
			requestAnimationFrame: (frame: () => void) => frames.push(frame),
			cancelAnimationFrame: () => {},
		});
		const effect = new Effect();
		try {
			bufferControl(effect, watch);
			frames[0]();
			expect(document.find("buffer-canvas").map((canvas) => canvas.fills)).toEqual([
				[video ? STALLED : PLAYING],
				[audio ? STALLED : PLAYING],
			]);
		} finally {
			effect.close();
		}
	});
}

test("the delay slider leaves a joined player's own setting alone", async () => {
	const document = fakeDocument();
	using _globals = stubGlobals({ document, requestAnimationFrame: () => 0, cancelAnimationFrame: () => {} });
	const { watch, timeline } = delayControls("auto");
	const effect = new Effect();
	try {
		bufferControl(effect, watch);
		await yieldNow();
		const [slider] = document.find("buffer-visualization");
		const press = () => slider.dispatchEvent(Object.assign(new Event("keydown"), { key: "ArrowRight" }));
		press();
		expect(watch.delay).toBe("auto");
		timeline.set({ kind: "apart" });
		await yieldNow();
		press();
		expect(watch.delay).toEqual(Duration.millis(310));
	} finally {
		effect.close();
	}
});
