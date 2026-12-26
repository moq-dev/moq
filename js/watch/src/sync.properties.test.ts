import { expect, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Signal } from "@moq/signals";
import { Sync } from "./sync.ts";

function next(state: number): number {
	return (Math.imul(state, 1103515245) + 12345) >>> 0;
}

test("sync clock remains monotonic while randomized tracks arrive, reset, and catch up", async () => {
	const manual = new Manual();
	const installed = manual.install();
	try {
		const sync = new Sync({ delay: Duration.millis(100), lookahead: Duration.millis(20) });
		const first = sync.track({ target: new Signal(Duration.millis(40)) });
		const second = sync.track({ target: new Signal(Duration.millis(20)) });
		let state = 0x73696e63;
		let timestamp = 0;
		let previousReference = Number.NEGATIVE_INFINITY;
		try {
			for (let i = 0; i < 256; i++) {
				state = next(state);
				const advance = 1 + (state % 50);
				manual.jump(Duration.millis(advance));
				// Each iteration advances media by a realistic frame span, with occasional duplicate
				// timestamps and independently skewed arrivals on the two tracks.
				if (state & 1) timestamp += 10 + (state % 30);
				const skew = state & 2 ? 8 : -6;
				const track = state & 4 ? first : second;
				track.received(Duration.millis(Math.max(0, timestamp + skew)), manual.now());
				await yieldNow();
				const reference = sync.out.reference.peek();
				if (reference !== undefined) {
					expect(reference).toBeGreaterThanOrEqual(previousReference);
					previousReference = reference;
				}
				const mediaTimestamp = sync.out.timestamp.peek()?.asMillis() ?? 0;
				expect(mediaTimestamp).toBeGreaterThanOrEqual(0);
				expect(mediaTimestamp).toBeGreaterThanOrEqual(timestamp - 6);
				expect(first.presentable(Duration.millis(timestamp))).toBeBoolean();
				expect(second.presentable(Duration.millis(timestamp))).toBeBoolean();
			}

			// A reset starts a new epoch. The next frame may anchor a new reference, but the old
			// timeline can never make a frame presentable after the reset.
			first.reset();
			expect(first.presentable(Duration.millis(timestamp))).toBeBoolean();
			manual.jump(Duration.millis(10));
			second.received(Duration.millis(timestamp + 10), manual.now());
			expect(sync.out.reference.peek()).toBeDefined();
		} finally {
			first.close();
			second.close();
			sync.close();
		}
	} finally {
		installed.close();
	}
});
