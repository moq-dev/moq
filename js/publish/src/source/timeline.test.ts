import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { Duration, type Installed, Instant } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Timeline } from "./timeline.ts";

let installed: Installed;
beforeEach(() => {
	installed = new Manual().install();
});
afterEach(() => {
	installed.close();
});

const micro = (value: number): Duration => Duration.micros(value);
// A point on the clock, `value` microseconds past its origin.
const at = (value: number): Instant => Instant.ZERO.saturatingAdd(micro(value));

const ZERO = at(1_000_000);

// A file starting at zero and lasting `duration` seconds.
const span = (duration: number) => ({ start: 0, end: duration });

describe("Timeline", () => {
	test("offsets file timestamps onto the wall clock", () => {
		const timeline = new Timeline(ZERO, span(10));

		expect(timeline.at(0, 0)).toEqual(ZERO);
		expect(timeline.at(2_500_000, 0)).toEqual(at(3_500_000));
	});

	test("shifts each loop by the file duration", () => {
		const timeline = new Timeline(ZERO, span(10));

		expect(timeline.at(0, 1)).toEqual(at(11_000_000));
		expect(timeline.at(0, 3)).toEqual(at(31_000_000));
		expect(timeline.at(4_000_000, 2)).toEqual(at(25_000_000));
	});

	// The encoder rejects a timestamp that goes backwards, so the wrap has to stay monotonic even
	// though the file's own timestamps reset to zero on every pass.
	test("stays monotonic across a wrap", () => {
		const timeline = new Timeline(ZERO, span(10));

		const endOfLoop = timeline.at(9_900_000, 0);
		const startOfNext = timeline.at(0, 1);

		expect(startOfNext.gt(endOfLoop)).toBe(true);
	});

	// A duration we can't trust would make every loop land on top of the last one, so play once.
	test.each([
		["zero", 0],
		["negative", -1],
		["infinite", Number.POSITIVE_INFINITY],
		["unknown", Number.NaN],
	])("does not loop on a %s duration", (_name, duration) => {
		const timeline = new Timeline(ZERO, span(duration));

		expect(timeline.loops).toBe(false);
		expect(timeline.at(5_000_000, 0)).toEqual(at(6_000_000));
	});

	test("keeps a negative file timestamp signed until it lands on the clock", () => {
		const timeline = new Timeline(ZERO, span(10));

		// A sample stamped before the span's start lands before the anchor, not at an error.
		expect(timeline.at(-20_000, 0)).toEqual(at(980_000));
		expect(timeline.at(-20_000, 1)).toEqual(at(10_980_000));
		// Past the clock's origin it saturates there.
		expect(timeline.at(-2_000_000, 0)).toEqual(Instant.ZERO);
	});

	test("maps a loop boundary of a duration with no exact binary form to the next pass", () => {
		const timeline = new Timeline(Instant.ZERO, span(1.1));

		expect(timeline.position(Instant.ZERO.saturatingAdd(Duration.millis(1100)))).toEqual({
			micros: 0,
			loop: 1,
		});
		expect(timeline.position(Instant.ZERO.saturatingAdd(Duration.millis(3300)))).toEqual({
			micros: 0,
			loop: 3,
		});
	});

	test("loops on a usable duration", () => {
		expect(new Timeline(ZERO, span(10)).loops).toBe(true);
	});

	test("maps a wall clock time back to its pass and file timestamp", () => {
		const timeline = new Timeline(ZERO, span(10));

		expect(timeline.position(at(500_000))).toEqual({ micros: 0, loop: 0 });
		expect(timeline.position(at(3_500_000))).toEqual({ micros: 2_500_000, loop: 0 });
		expect(timeline.position(at(26_000_000))).toEqual({ micros: 5_000_000, loop: 2 });
		expect(timeline.position(timeline.at(4_000_000, 3))).toEqual({ micros: 4_000_000, loop: 3 });
		expect(new Timeline(ZERO, span(0)).position(at(26_000_000))).toEqual({ micros: 25_000_000, loop: 0 });
	});

	test("anchors a negative start, such as audio priming an edit list shifts before zero", () => {
		const timeline = new Timeline(ZERO, { start: -0.02, end: 10 });

		expect(timeline.at(-20_000, 0)).toEqual(ZERO);
		expect(timeline.at(0, 0)).toEqual(at(1_020_000));
		expect(timeline.at(-20_000, 1)).toEqual(at(11_020_000));
		expect(timeline.position(at(11_030_000))).toEqual({ micros: -10_000, loop: 1 });
	});

	// An MPEG-TS PTS starts wherever the recording did, which must not delay the first pass.
	test("anchors the span's start rather than zero", () => {
		const timeline = new Timeline(ZERO, { start: 120, end: 121 });

		expect(timeline.at(120_000_000, 0)).toEqual(ZERO);
		// A track starting later keeps its offset from the earliest on every pass.
		expect(timeline.at(120_500_000, 0)).toEqual(at(1_500_000));
		expect(timeline.at(120_500_000, 1)).toEqual(at(2_500_000));
		expect(timeline.at(120_000_000, 1)).toEqual(at(2_000_000));
		expect(timeline.position(at(2_250_000))).toEqual({ micros: 120_250_000, loop: 1 });
	});
});
