import { expect, test } from "bun:test";
import { Time, Varint } from "@moq/net";
import { decode, encode, Format } from "./loc.ts";

const PROP_TIMESCALE = 0x08;
const PROP_TIMESTAMP = 0x10;
const PROP_TIMESTAMP_DRAFT03 = 0x06;

function buildFrame(props: Uint8Array, payload: Uint8Array): Uint8Array {
	return concat(Varint.encode(props.byteLength), props, payload);
}

function concat(...parts: Uint8Array[]): Uint8Array {
	const out = new Uint8Array(parts.reduce((n, p) => n + p.byteLength, 0));
	let offset = 0;
	for (const part of parts) {
		out.set(part, offset);
		offset += part.byteLength;
	}
	return out;
}

test("encode and decode round-trip with and without a timescale", () => {
	const payload = new Uint8Array([0xde, 0xad, 0xbe, 0xef]);
	for (const timescale of [undefined, Time.Timescale(1), Time.Timescale(48_000), Time.Timescale(90_000)]) {
		const frame =
			timescale === undefined ? { timestamp: 12_345, payload } : { timestamp: 12_345, timescale, payload };
		expect(decode(encode(frame))).toEqual(frame);
	}
});

test("encode writes only the timestamp property without a timescale", () => {
	const payload = new Uint8Array([0xaa]);
	expect(encode({ timestamp: 7, payload })).toEqual(
		buildFrame(concat(Varint.encode(PROP_TIMESTAMP), Varint.encode(7)), payload),
	);
});

test("encode writes the timescale before the timestamp, delta-encoded", () => {
	const payload = new Uint8Array([0xaa]);
	const props = concat(
		Varint.encode(PROP_TIMESCALE),
		Varint.encode(48_000),
		Varint.encode(PROP_TIMESTAMP - PROP_TIMESCALE),
		Varint.encode(96_000),
	);
	expect(encode({ timestamp: 96_000, timescale: Time.Timescale(48_000), payload })).toEqual(
		buildFrame(props, payload),
	);
});

test("decode reads the raw timestamp and per-frame timescale", () => {
	const props = concat(
		Varint.encode(PROP_TIMESCALE),
		Varint.encode(48_000),
		Varint.encode(PROP_TIMESTAMP - PROP_TIMESCALE),
		Varint.encode(96_000),
	);
	const frame = decode(buildFrame(props, new Uint8Array()));
	expect(frame.timestamp).toBe(96_000);
	expect(frame.timescale).toBe(Time.Timescale(48_000));
	expect(frame.payload.byteLength).toBe(0);
});

test("decode skips unknown odd-typed properties", () => {
	// 0x0d video config bytes [1,2,3], then 0x10 (delta 3) timestamp
	const props = concat(
		Varint.encode(0x0d),
		Varint.encode(3),
		new Uint8Array([0x01, 0x02, 0x03]),
		Varint.encode(PROP_TIMESTAMP - 0x0d),
		Varint.encode(10),
	);
	const payload = new Uint8Array([0xaa]);
	expect(decode(buildFrame(props, payload))).toEqual({ timestamp: 10, payload });
});

test("decode skips an unknown property whose value needs all 62 bits", () => {
	const props = concat(
		Varint.encode(0x02),
		Varint.encode(2n ** 62n - 1n),
		Varint.encode(PROP_TIMESTAMP - 0x02),
		Varint.encode(1_000),
	);
	expect(decode(buildFrame(props, new Uint8Array([1]))).timestamp).toBe(1_000);
});

test("decode skips unknown properties whose type ids need more than 53 bits", () => {
	// Timestamp, then an even id at 2^62 + 14 and an odd id one past it.
	const props = concat(
		Varint.encode(PROP_TIMESTAMP),
		Varint.encode(7),
		Varint.encode(2n ** 62n - 2n),
		Varint.encode(1),
		Varint.encode(1),
		Varint.encode(2),
		new Uint8Array([0xaa, 0xbb]),
	);
	expect(decode(buildFrame(props, new Uint8Array([1]))).timestamp).toBe(7);
});

test("decode rejects property type ids past 64 bits", () => {
	// Five even deltas near 2^62, each with a zero value, carry the id past 2^64.
	const step = concat(Varint.encode(2n ** 62n - 2n), Varint.encode(0));
	const props = concat(Varint.encode(PROP_TIMESTAMP), Varint.encode(7), step, step, step, step, step);
	expect(() => decode(buildFrame(props, new Uint8Array([1])))).toThrow("exceeds 64 bits");
});

test("decode reads the draft-03 timestamp property", () => {
	const props = concat(Varint.encode(PROP_TIMESTAMP_DRAFT03), Varint.encode(4242));
	expect(decode(buildFrame(props, new Uint8Array([0x01]))).timestamp).toBe(4242);
});

test("decode rejects a repeated timestamp or timescale", () => {
	const read = (...ids: number[]) => {
		const props = ids.flatMap((id, i) => [Varint.encode(id - (ids[i - 1] ?? 0)), Varint.encode(1000)]);
		return decode(buildFrame(concat(...props), new Uint8Array([0xaa])));
	};
	expect(() => read(PROP_TIMESCALE, PROP_TIMESCALE, PROP_TIMESTAMP)).toThrow(/repeated timescale/);
	expect(() => read(PROP_TIMESTAMP, PROP_TIMESTAMP)).toThrow(/repeated timestamp/);
	expect(() => read(PROP_TIMESTAMP_DRAFT03, PROP_TIMESTAMP_DRAFT03)).toThrow(/repeated timestamp/);
	expect(() => read(PROP_TIMESTAMP_DRAFT03, PROP_TIMESTAMP)).toThrow(/repeated timestamp/);
	// A repeated property we don't read is still skipped.
	expect(read(0x02, 0x02, PROP_TIMESTAMP).timestamp).toBe(1000);
});

test("decode throws when the timestamp property is missing", () => {
	const props = concat(Varint.encode(PROP_TIMESCALE), Varint.encode(1000));
	expect(() => decode(buildFrame(props, new Uint8Array([0xff])))).toThrow(/timestamp/);
	expect(() => decode(buildFrame(new Uint8Array(), new Uint8Array([0xff])))).toThrow(/timestamp/);
});

test("decode rejects a zero per-frame timescale", () => {
	const props = concat(
		Varint.encode(PROP_TIMESCALE),
		Varint.encode(0),
		Varint.encode(PROP_TIMESTAMP - PROP_TIMESCALE),
		Varint.encode(10),
	);
	expect(() => decode(buildFrame(props, new Uint8Array([0xaa])))).toThrow(/timescale/);
});

test("decode throws when properties_length exceeds frame size", () => {
	expect(() => decode(concat(Varint.encode(100), new Uint8Array([0x10])))).toThrow();
});

test("decode rejects a timestamp past 2^53 - 1 instead of rounding", () => {
	const props = concat(Varint.encode(PROP_TIMESTAMP), Varint.encode(2n ** 53n));
	expect(() => decode(buildFrame(props, new Uint8Array()))).toThrow(/larger than 53-bits/);
});

test("decode rejects a rescaled timestamp that exceeds safe microseconds", () => {
	const props = concat(
		Varint.encode(PROP_TIMESCALE),
		Varint.encode(1),
		Varint.encode(PROP_TIMESTAMP - PROP_TIMESCALE),
		Varint.encode(Number.MAX_SAFE_INTEGER),
	);
	expect(() => new Format().decode(buildFrame(props, new Uint8Array()))).toThrow(/Number.MAX_SAFE_INTEGER/);
});

test("encode refuses a timestamp decode could not read back", () => {
	for (const timestamp of [2 ** 53, -1, 1.5]) {
		expect(() => encode({ timestamp, payload: new Uint8Array() })).toThrow(RangeError);
	}
});
