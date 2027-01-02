import { expect, test } from "bun:test";
import { Audio, contains, micros, u53, Video } from "./index.ts";

test("presentation windows compare timestamps without a common-clock rounding error", () => {
	const config = { start: u53(48_000), end: u53(96_000), timescale: u53(48_000) };
	expect(contains(config, { value: 1, timescale: 1 })).toBe(true);
	expect(contains(config, { value: 2, timescale: 1 })).toBe(false);
	expect(contains({ start: u53(90_000), timescale: u53(90_000) }, { value: 48_000, timescale: 48_000 })).toBe(true);
});

test("presentation windows accept fractional clock timestamps", () => {
	const config = { start: u53(1), end: u53(2), timescale: u53(1) };
	expect(contains(config, { value: 1.5, timescale: 1 })).toBe(true);
	expect(contains(config, { value: 2.1, timescale: 1 })).toBe(false);
	expect(contains({ start: u53(1_500), timescale: u53(1_000) }, { value: 1.75, timescale: 1 })).toBe(true);
});

test("presentation windows compare exact products at a 90 kHz epoch", () => {
	const epoch = 1_700_000_000 * 90_000;
	// The largest double below the next tick rounds up to the same product.
	const timestamp = { value: 1_700_000_000.000011, timescale: 1 };
	expect(contains({ start: u53(epoch), end: u53(epoch + 1), timescale: u53(90_000) }, timestamp)).toBe(true);
});

test("presentation windows keep fractions that round up during multiplication", () => {
	// The double nearest 0.3 is just below 3/10, even though 0.3 * 10 rounds to 3.
	const timestamp = { value: 0.3, timescale: 1 };
	expect(contains({ start: u53(3), timescale: u53(10) }, timestamp)).toBe(false);
	expect(contains({ end: u53(3), timescale: u53(10) }, timestamp)).toBe(true);
});

test("presentation windows retain a fraction below the scaled epoch rounding step", () => {
	const epoch = 1_000_000_000;
	const boundary = epoch * 90_000 + 900;
	const config = { start: u53(boundary), timescale: u53(90_000) };
	const timestamp = { value: epoch + 0.01, timescale: 1 };
	expect(contains(config, timestamp)).toBe(false);
	expect(contains({ end: u53(boundary), timescale: u53(90_000) }, timestamp)).toBe(true);
});

test("window endpoint conversion rounds up across media timescales", () => {
	expect(micros(u53(1), 1_000)).toBe(1_000);
	expect(micros(u53(1), 48_000)).toBe(21);
	expect(micros(u53(1), 90_000)).toBe(12);
	expect(micros(u53(1), 1_000_000)).toBe(1);
});

test("rankedAt omits renditions outside the playhead window", () => {
	const container = { kind: "legacy" } as const;
	const renditions = {
		old: { codec: "opus" as const, container, sampleRate: u53(48_000), numberOfChannels: u53(2), end: u53(1_000) },
		new: {
			codec: "opus" as const,
			container,
			sampleRate: u53(48_000),
			numberOfChannels: u53(2),
			start: u53(1_000),
		},
	};
	expect(Audio.rankedAt(renditions, { value: 999, timescale: 1_000 }).map(([name]) => name)).toEqual(["old"]);
	expect(Audio.rankedAt(renditions, { value: 1_000, timescale: 1_000 }).map(([name]) => name)).toEqual(["new"]);

	const video = {
		old: { codec: "avc1.64001f" as const, container, end: u53(1_000) },
		new: { codec: "avc1.64001f" as const, container, start: u53(1_000) },
	};
	expect(Video.rankedAt(video, { value: 1_000, timescale: 1_000 }).map(([name]) => name)).toEqual(["new"]);
});
