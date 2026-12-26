import { expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import { stubGlobals } from "@moq/common/test";
import { Effect, type Getter, Signal } from "@moq/signals";
import type MoqWatch from "../../element.ts";
import type { BufferedRanges } from "../../index.ts";
import { bufferControl } from "./buffer-control.ts";
import { fakeDocument } from "./fake-dom.test-util.ts";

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
		const watch = {
			sync: { now: () => Duration.ZERO, out: { delay } },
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
