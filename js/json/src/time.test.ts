import { afterEach, beforeEach, expect, test } from "bun:test";
import type { Installed } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Time, Track } from "@moq/net";
import { Producer } from "./snapshot/producer.ts";
import { next } from "./time.ts";

let installed: Installed;
beforeEach(() => {
	installed = new Manual().install();
});
afterEach(() => {
	installed.close();
});

test("next compares and bumps in the track's timescale", () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO });
	const at = Time.Timestamp.fromMillis(5);
	expect(next(track, at)).toBe(at);

	track.appendGroup({ payload: new Uint8Array(), timestamp: at });
	// 5ms is 5000us, the newest start: a tie moves one microsecond past it, not one millisecond.
	const tie = next(track, at);
	expect(tie.scale).toBe(Time.Timescale.MICRO);
	expect(tie.value).toBe(5001);

	// A millisecond past 5000us passes it, though its own timescale is coarser than the track's.
	const later = Time.Timestamp.fromMillis(6);
	expect(next(track, later)).toBe(later);
});

test("next bumps a millisecond write that ties a finer start", () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO });
	track.appendGroup({ payload: new Uint8Array(), timestamp: new Time.Timestamp(5_500, Time.Timescale.MICRO) });
	// 5ms floors to 5000us, behind 5500us: in its own scale it would compare 5 against 5500.
	expect(next(track, Time.Timestamp.fromMillis(5)).value).toBe(5501);
});

test("a clock-stamped snapshot clears the last delta's tick", () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MILLI });
	const producer = new Producer<{ n: number | null }>({ track });
	producer.update({ n: 1 }, Time.Timestamp.fromMillis(0));
	const at = Time.Timestamp.fromMillis(10);
	producer.update({ n: 2 }, at);
	producer.update({ n: null }, next(track, at));
	expect(track.largest()?.group).toBe(11n);
	producer.finish();
});
