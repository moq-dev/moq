import { expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Varint } from "@moq/net";
import { Format } from "./loc.ts";

const PROP_TIMESCALE = 0x08;
const PROP_TIMESTAMP = 0x10;

function buildFrame(props: Uint8Array, payload: Uint8Array): Uint8Array {
	const lenBytes = Varint.encode(props.byteLength);
	const out = new Uint8Array(lenBytes.byteLength + props.byteLength + payload.byteLength);
	out.set(lenBytes, 0);
	out.set(props, lenBytes.byteLength);
	out.set(payload, lenBytes.byteLength + props.byteLength);
	return out;
}

function concat(...parts: Uint8Array[]): Uint8Array {
	const total = parts.reduce((n, p) => n + p.byteLength, 0);
	const out = new Uint8Array(total);
	let offset = 0;
	for (const part of parts) {
		out.set(part, offset);
		offset += part.byteLength;
	}
	return out;
}

test("Format treats an empty payload as a duration marker", () => {
	const props = concat(Varint.encode(PROP_TIMESTAMP), Varint.encode(33_000));
	const frame = buildFrame(props, new Uint8Array());
	const fmt = new Format("video");
	const [decoded] = fmt.decode(frame);
	expect(decoded.payload.byteLength).toBe(0);
	expect(fmt.end(decoded)).toEqual(Duration.micros(33_000));
});

test("Format preserves empty data payloads", () => {
	const props = concat(Varint.encode(PROP_TIMESTAMP), Varint.encode(33_000));
	const fmt = new Format();
	const [decoded] = fmt.decode(buildFrame(props, new Uint8Array()));
	expect(decoded.payload.byteLength).toBe(0);
	expect(fmt.end(decoded)).toBeUndefined();
});

test("Format decodes no frame from a data track's empty object and throws on a media track's", () => {
	expect(new Format("data").decode(new Uint8Array(0))).toEqual([]);
	expect(() => new Format("video").decode(new Uint8Array(0))).toThrow();
});

test("Format decodes timestamp at default microseconds timescale", () => {
	const props = concat(Varint.encode(PROP_TIMESTAMP), Varint.encode(12_345));
	const payload = new Uint8Array([0xde, 0xad, 0xbe, 0xef]);
	const frame = buildFrame(props, payload);

	const fmt = new Format();
	const [decoded] = fmt.decode(frame);

	expect(decoded.timestamp).toEqual(Duration.micros(12_345));
	expect(decoded.payload).toEqual(payload);
	expect(decoded.keyframe).toBe(false);
});

test("Format honors per-frame timescale property", () => {
	// timestamp = 96000 at per-frame timescale 48000 -> 2 seconds = 2_000_000 micros
	const props = concat(
		Varint.encode(PROP_TIMESCALE),
		Varint.encode(48_000),
		Varint.encode(PROP_TIMESTAMP - PROP_TIMESCALE), // delta to 0x10
		Varint.encode(96_000),
	);
	const frame = buildFrame(props, new Uint8Array());

	const fmt = new Format();
	const [decoded] = fmt.decode(frame);

	expect(decoded.timestamp).toEqual(Duration.micros(2_000_000));
});

test("Format rescales a large timestamp exactly", () => {
	// 2^42 ticks at 90 kHz: the product with 10^6 passes 2^53, while the result remains safe.
	const props = concat(
		Varint.encode(PROP_TIMESCALE),
		Varint.encode(90_000),
		Varint.encode(PROP_TIMESTAMP - PROP_TIMESCALE),
		Varint.encode(2 ** 42),
	);
	const [decoded] = new Format().decode(buildFrame(props, new Uint8Array()));
	expect(decoded.timestamp).toEqual(Duration.micros(Number((2n ** 42n * 1_000_000n + 45_000n) / 90_000n)));
});
