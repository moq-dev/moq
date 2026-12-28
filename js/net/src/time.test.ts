import { expect, test } from "bun:test";
import { Duration, Instant, Wall } from "@moq/clock";
import { floorAt, Timescale, Timestamp } from "./time.ts";

test("Timescale accepts the safe integer range", () => {
	expect(Timescale(1)).toBe(Timescale.SECOND);
	expect(Timescale(Number.MAX_SAFE_INTEGER)).toBe(Number.MAX_SAFE_INTEGER as Timescale);
});

test("Timescale rejects values that cannot encode losslessly", () => {
	for (const value of [
		0,
		-1,
		1.5,
		Number.NaN,
		Number.POSITIVE_INFINITY,
		Number.NEGATIVE_INFINITY,
		Number.MAX_SAFE_INTEGER + 1,
		2 ** 62,
		2 ** 62 + 1,
		1e100,
	]) {
		expect(() => Timescale(value)).toThrow(RangeError);
	}
});

test("Timestamp round-trips milliseconds from each clock origin", () => {
	for (const ms of [0, 1.125, 1_700_000_000_000.25, Number.MAX_SAFE_INTEGER]) {
		const elapsed = Duration.millis(ms);
		const instant = Instant.ZERO.saturatingAdd(elapsed);
		const wall = Wall.unixMillis(ms);
		const at = Timestamp.fromInstant(instant);
		expect(at).toEqual(Timestamp.fromMillis(ms));
		expect(Instant.ZERO.checkedAdd(Duration.millis(at.asMillis()))).toEqual(instant);
		expect(Duration.millis(Timestamp.fromDuration(elapsed).asMillis())).toEqual(elapsed);
		expect(Wall.unixMillis(Timestamp.fromWall(wall).asMillis())).toEqual(wall);
	}
});

test("Timestamp rejects clock readings past the safe millisecond range", () => {
	const ms = Number.MAX_SAFE_INTEGER + 1;
	const elapsed = Duration.millis(ms);
	expect(() => Timestamp.fromInstant(Instant.ZERO.saturatingAdd(elapsed))).toThrow(RangeError);
	expect(() => Timestamp.fromDuration(elapsed)).toThrow(RangeError);
	expect(() => Timestamp.fromWall(Wall.unixMillis(ms))).toThrow(RangeError);
});

test("Timestamp rejects negative values", () => {
	expect(() => new Timestamp(-1, Timescale.MILLI)).toThrow();
	expect(() => Timestamp.fromMicros(-1)).toThrow();
});

test("Timestamp rejects non-finite values", () => {
	expect(() => new Timestamp(Number.NaN, Timescale.MILLI)).toThrow();
	expect(() => Timestamp.fromMillis(Number.POSITIVE_INFINITY)).toThrow();
});

test("Timestamp accepts fractional values in the safe range", () => {
	expect(new Timestamp(1.5, Timescale.MILLI).value).toBe(1.5);
	expect(new Timestamp(0, Timescale.MILLI).value).toBe(0);
	expect(new Timestamp(Number.MAX_SAFE_INTEGER, Timescale.MILLI).value).toBe(Number.MAX_SAFE_INTEGER);
});

test("Timestamp rejects values past the safe integer range", () => {
	expect(() => new Timestamp(Number.MAX_SAFE_INTEGER + 1, Timescale.MILLI)).toThrow(RangeError);
	expect(() => new Timestamp(2 ** 62, Timescale.MILLI)).toThrow(RangeError);
});

test("Timestamp.as converts within the safe range", () => {
	expect(Timestamp.fromMillis(2000).as(Timescale.MICRO)).toBe(2_000_000);
	expect(Timestamp.fromMillis(2000).as(Timescale.MILLI)).toBe(2000);
	expect(Timestamp.fromMicros(2_000_000).as(Timescale.MILLI)).toBe(2000);
});

test("Timestamp.as rejects conversions past the safe integer range", () => {
	// Source value and destination scale are each legal; the converted wire value is not.
	expect(() => Timestamp.fromMillis(2000).as(Timescale(Number.MAX_SAFE_INTEGER))).toThrow(RangeError);
});

test("Timestamp.isBefore orders across scales exactly", () => {
	expect(Timestamp.fromMillis(1).isBefore(Timestamp.fromMicros(1_001))).toBe(true);
	expect(Timestamp.fromMillis(1).isBefore(Timestamp.fromMicros(1_000))).toBe(false);
	expect(Timestamp.fromMicros(1_000).isBefore(Timestamp.fromMillis(1))).toBe(false);
	// Products past 2^53 still compare exactly.
	const micros = new Timestamp(Number.MAX_SAFE_INTEGER, Timescale.MICRO);
	const millis = new Timestamp(Number.MAX_SAFE_INTEGER - 1, Timescale.MILLI);
	expect(micros.isBefore(millis)).toBe(true);
	expect(millis.isBefore(micros)).toBe(false);
	expect(new Timestamp(0.5, Timescale.SECOND).isBefore(Timestamp.fromMillis(501))).toBe(true);
});

test("Timestamp.unscaled carries a group key as its value, with no scale", () => {
	const key = Timestamp.unscaled(7n);
	expect(key.value).toBe(7);
	expect(key.scale).toBeUndefined();
	expect(Timestamp.unscaled(7)).toEqual(key);
	expect(key).not.toEqual(Timestamp.unscaled(8n));
	for (const bad of [-1, 1.5, Number.NaN, Number.MAX_SAFE_INTEGER + 1])
		expect(() => Timestamp.unscaled(bad)).toThrow(RangeError);
	expect(() => Timestamp.unscaled(-1n)).toThrow(RangeError);
	expect(() => Timestamp.unscaled(BigInt(Number.MAX_SAFE_INTEGER) + 1n)).toThrow(RangeError);
});

test("unscaled timestamps order by key, up to the largest safe one", () => {
	const max = Timestamp.unscaled(Number.MAX_SAFE_INTEGER);
	expect(max.value).toBe(Number.MAX_SAFE_INTEGER);
	const below = Timestamp.unscaled(Number.MAX_SAFE_INTEGER - 1);
	expect(below.isBefore(max)).toBe(true);
	expect(max.isBefore(below)).toBe(false);
	expect(max.isBefore(Timestamp.fromMillis(0))).toBe(false);
	expect(Timestamp.fromMillis(0).isBefore(max)).toBe(false);
});

test("Timestamp conversions refuse an unscaled timestamp", () => {
	const key = Timestamp.unscaled(1000n);
	expect(() => key.as(Timescale.MILLI)).toThrow(RangeError);
	expect(() => key.asMillis()).toThrow(RangeError);
	expect(() => key.asMicros()).toThrow(RangeError);
	expect(() => key.asSecs()).toThrow(RangeError);
	expect(() => key.asNanos()).toThrow(RangeError);
	expect(() => floorAt(key, Timescale.MILLI)).toThrow(RangeError);
});

test("Timestamp.isBefore orders unscaled keys, and a scaled against an unscaled not at all", () => {
	expect(Timestamp.unscaled(1n).isBefore(Timestamp.unscaled(2n))).toBe(true);
	expect(Timestamp.unscaled(2n).isBefore(Timestamp.unscaled(1n))).toBe(false);
	expect(Timestamp.unscaled(2n).isBefore(Timestamp.unscaled(2n))).toBe(false);
	// Rust's `partial_cmp` is `None` here, so neither is before the other.
	expect(Timestamp.unscaled(1n).isBefore(Timestamp.fromMillis(2))).toBe(false);
	expect(Timestamp.fromMillis(2).isBefore(Timestamp.unscaled(1n))).toBe(false);
	expect(Timestamp.fromMillis(0).isBefore(Timestamp.unscaled(5n))).toBe(false);
});

test("Timestamp converts between seconds and nanoseconds", () => {
	expect(Timestamp.fromSecs(2).asMillis()).toBe(2_000);
	expect(Timestamp.fromNanos(1_500_000).asMillis()).toBe(1.5);
	expect(Timestamp.fromMillis(3).asNanos()).toBe(3_000_000);
	expect(Timestamp.fromMicros(2_500_000).asSecs()).toBe(2.5);
});
