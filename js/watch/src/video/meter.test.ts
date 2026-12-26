import { describe, expect, it } from "bun:test";
import { Duration } from "@moq/clock";
import { Meter } from "./meter.ts";

function frame(ms: number, bytes: number, keyframe = false) {
	return { payload: new Uint8Array(bytes), timestamp: Duration.millis(ms), keyframe };
}

describe("Meter", () => {
	it("measures the bytes between group starts at least a second apart over the media between them", () => {
		const meter = new Meter();
		const rates: (number | undefined)[] = [];
		// 500 ms groups of a 20 kB keyframe and four 5 kB deltas: 80 kB a second, 640 kb/s.
		for (const start of [0, 500, 1000, 1500, 2000]) {
			rates.push(meter.frame(frame(start, 20_000, true)));
			for (let ms = start + 100; ms < start + 500; ms += 100) rates.push(meter.frame(frame(ms, 5_000)));
		}
		// The 500 ms group start is under a second in, so only the 1 s and 2 s ones close a window.
		expect(rates.filter((rate) => rate !== undefined)).toEqual([640_000, 640_000]);
		expect(rates[10]).toBe(640_000);
	});

	it("counts only what arrived, so groups skipped or cut short measure less than the media needs", () => {
		const meter = new Meter();
		meter.frame(frame(0, 20_000, true));
		// The rest of this group and all of the next were never read.
		expect(meter.frame(frame(1000, 20_000, true))).toBe(160_000);
	});

	it("starts over at a group start before the window's, as a new timeline", () => {
		const meter = new Meter();
		meter.frame(frame(5000, 1_000_000, true));
		meter.frame(frame(5500, 1_000_000));
		// A seek back: the megabytes read past 5 s are not this window's.
		expect(meter.frame(frame(0, 10_000, true))).toBeUndefined();
		meter.frame(frame(500, 10_000));
		expect(meter.frame(frame(1000, 10_000, true))).toBe(160_000);
	});

	it("measures nothing before the first group start", () => {
		const meter = new Meter();
		// A join mid-group reads deltas first, with no start to time them from.
		meter.frame(frame(0, 1_000_000));
		meter.frame(frame(100, 10_000, true));
		expect(meter.frame(frame(1100, 10_000, true))).toBe(80_000);
	});
});
