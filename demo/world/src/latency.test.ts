import { expect, test } from "bun:test";
import { Signals } from "@moq/net";
import { Latency, residual } from "./latency.ts";
import type { FrameTiming } from "./schemas.ts";

const timing = (viewer: string, sequence: number, timestampUs: number): FrameTiming => ({
	viewer,
	sequence,
	timestampUs,
	waitMs: 1,
	sceneMs: 2,
	encodeMs: 3,
	producerRttMs: 4,
});

const noMarker = () => undefined;

function shared(): Latency {
	const latency = new Latency(new Signals.Signal(false));
	latency.timing = true;
	return latency;
}

test("a frame and its timing match by timestamp in either order", () => {
	const latency = shared();
	latency.sent(1, 100);
	latency.sent(2, 120);

	// The frame paints first.
	expect(latency.painted({ timestampUs: 5_000, at: 150 }, noMarker)).toBeUndefined();
	const first = latency.timed([timing("me", 1, 5_000)], "me");
	expect(first).toMatchObject({ sequence: 1, totalMs: 50 });

	// The timing arrives first, repeating what was already measured.
	expect(latency.timed([timing("me", 1, 5_000), timing("me", 2, 6_000)], "me")).toBeUndefined();
	expect(latency.painted({ timestampUs: 6_000, at: 190 }, noMarker)).toMatchObject({ sequence: 2, totalMs: 70 });
});

test("a later frame measures an input whose first frame was skipped", () => {
	const latency = shared();
	latency.sent(1, 100);
	latency.timed([timing("me", 1, 5_000), timing("me", 1, 6_000)], "me");
	expect(latency.painted({ timestampUs: 6_000, at: 160 }, noMarker)).toMatchObject({ sequence: 1, totalMs: 60 });
	expect(latency.painted({ timestampUs: 5_000, at: 170 }, noMarker)).toBeUndefined();
});

test("another viewer's equal sequence neither measures nor evicts this one's input", () => {
	const latency = shared();
	latency.sent(7, 100);
	expect(latency.painted({ timestampUs: 5_000, at: 110 }, noMarker)).toBeUndefined();
	expect(latency.timed([timing("other", 7, 5_000)], "me")).toBeUndefined();
	// Nor does one while this viewer publishes nothing.
	expect(latency.timed([timing("other", 7, 5_000)], undefined)).toBeUndefined();

	latency.painted({ timestampUs: 6_000, at: 150 }, noMarker);
	const sample = latency.timed([timing("other", 7, 5_000), timing("me", 7, 6_000)], "me");
	expect(sample).toMatchObject({ sequence: 7, totalMs: 50, timestampUs: 6_000 });
});

test("a marker alone neither measures nor evicts an input in a shared world", () => {
	for (const available of [undefined, true, false]) {
		const latency = shared();
		latency.timing = available;
		latency.sent(7, 100);
		expect(latency.painted({ timestampUs: 5_000, at: 110 }, () => 7)).toBeUndefined();
		// The input still awaits its own timing.
		expect(latency.timed([timing("me", 7, 5_000)], "me")).toMatchObject({ sequence: 7, totalMs: 10 });
	}
});

test("a marker answers a single viewer only without frame timing", () => {
	const latency = new Latency(new Signals.Signal(true));
	latency.sent(1, 100);
	latency.sent(2, 110);
	expect(latency.painted({ timestampUs: 5_000, at: 120 }, () => 2)).toBeUndefined();
	latency.timing = false;
	// A marker left from before a reload names nothing pending, so it changes nothing.
	expect(latency.painted({ timestampUs: 5_000, at: 120 }, () => 900)).toBeUndefined();
	expect(latency.painted({ timestampUs: 6_000, at: 150 }, () => 1)).toMatchObject({ sequence: 1, totalMs: 50 });
	const sample = latency.painted({ timestampUs: 7_000, at: 170 }, () => 2);
	expect(sample).toMatchObject({ sequence: 2, totalMs: 60 });
	expect(sample?.producer).toBeUndefined();
	expect(latency.painted({ timestampUs: 8_000, at: 180 }, () => 2)).toBeUndefined();
});

test("the residual leaves out only what was measured", () => {
	const sample = { timestampUs: 0, at: 0, sequence: 1, totalMs: 100, decodeMs: 5, renderMs: 6 };
	expect(residual(sample, undefined)).toBe(89);
	expect(residual({ ...sample, producer: timing("me", 1, 0) }, 10)).toBe(69);
	expect(residual({ ...sample, producer: { ...timing("me", 1, 0), producerRttMs: null } }, 10)).toBe(73);
});
