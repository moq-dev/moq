/**
 * The Low Overhead Container (LOC), as defined in draft-ietf-moq-loc-04: the {@link Format} a hang
 * track reads, plus {@link encode} and {@link decode} for a single frame.
 *
 * A LOC frame is a varint `properties_length`, a block of delta-encoded properties in ascending
 * type order, and the codec bitstream. Even types carry one varint value, odd types carry
 * length-prefixed bytes. Only 0x08 (Timescale) and 0x10 (Timestamp) are read; every other
 * property is skipped on decode and never written on encode.
 *
 * Timestamps and timescales are held as a `number`, so {@link decode} refuses one above
 * `Number.MAX_SAFE_INTEGER` (2^53 - 1) rather than rounding it. The wire allows 62 bits.
 *
 * @module
 */

import { Duration } from "@moq/clock";
import { Time, Varint } from "@moq/net";
import type { AudioConfig, VideoConfig } from "../catalog/index.ts";
import type { Format as ContainerFormat } from "./format.ts";
import { packetDuration } from "./legacy.ts";
import type { Frame as ContainerFrame } from "./types.ts";

// LOC's catalog convention: a frame with no 0x08 timescale property is in microseconds.
const MICROS = 1_000_000;

/**
 * The LOC hang container: each MoQ frame is one {@link Frame}, timed by its own property
 * block rather than the transport timestamp. Frames without a timescale property are in
 * microseconds.
 */
export class Format implements ContainerFormat {
	/** The kind of content carried by the track. */
	readonly kind: "audio" | "video" | "data";
	readonly #duration?: (payload: Uint8Array) => Duration | undefined;

	/** Configure endpoint metadata for a media kind. Opaque data is the default. */
	constructor(kind?: "audio" | "video" | "data");
	/** Read codec packet durations when the audio catalog entry states them. */
	constructor(config: AudioConfig | VideoConfig);
	constructor(config: AudioConfig | VideoConfig | "audio" | "video" | "data" = "data") {
		this.kind = typeof config === "string" ? config : "sampleRate" in config ? "audio" : "video";
		if (typeof config !== "string" && "sampleRate" in config) this.#duration = packetDuration(config);
	}

	/** Return the video-frame or audio-source endpoint for an empty codec payload. */
	end(frame: ContainerFrame): Duration | undefined {
		return this.kind !== "data" && frame.payload.byteLength === 0 ? frame.timestamp : undefined;
	}

	/** Decode one moq-net frame into its LOC frame. On a data track an object with no bytes is the discontinuity marker, so it decodes to no frame. Throws on malformed input. */
	decode(frame: Uint8Array): ContainerFrame[] {
		if (this.kind === "data" && frame.byteLength === 0) return [];
		const loc = decode(frame);
		const duration = this.#duration?.(loc.payload);
		return [{ payload: loc.payload, timestamp: micros(loc), keyframe: false, duration }];
	}
}

// The frame's timestamp rounded to whole microseconds. Rescaled in BigInt, since the product passes
// 2^53 long before the timestamp does.
function micros(frame: Frame): Duration {
	const scale = frame.timescale ?? MICROS;
	if (!Number.isSafeInteger(frame.timestamp) || frame.timestamp < 0) {
		throw new Error(`loc: timestamp must be a nonnegative safe integer: ${frame.timestamp}`);
	}
	if (!Number.isSafeInteger(scale) || scale <= 0) {
		throw new Error(`loc: timescale must be a positive safe integer: ${scale}`);
	}
	if (scale === MICROS) return Duration.micros(frame.timestamp);
	const big = BigInt(scale);
	const micros = (BigInt(frame.timestamp) * BigInt(MICROS) + big / 2n) / big;
	if (micros > BigInt(Number.MAX_SAFE_INTEGER)) {
		throw new Error(`loc: timestamp exceeds Number.MAX_SAFE_INTEGER: ${micros}`);
	}
	return Duration.micros(Number(micros));
}

/** A LOC frame: the codec bitstream plus its timing properties. */
export interface Frame {
	/**
	 * Presentation timestamp, in units of {@link timescale}, or of the catalog's default when it is absent.
	 * At most `Number.MAX_SAFE_INTEGER`.
	 */
	timestamp: number;
	/** Per-frame timescale override (property 0x08), absent when the frame relies on the catalog's default. */
	timescale?: Time.Timescale;
	/** The codec bitstream, the bytes after the property block. */
	payload: Uint8Array;
}

const PROP_TIMESCALE = 0x08;
const PROP_TIMESTAMP = 0x10;

// The Timestamp id from draft-ietf-moq-loc-03, accepted on decode only. Draft-03's
// body text and its IANA table disagreed (0x0A vs 0x06); this is the table's value,
// which is what shipped. Draft-04 assigns 0x0A to Secure Objects private properties,
// so it is not accepted here.
const PROP_TIMESTAMP_DRAFT03 = 0x06;

const PROP_TIMESCALE_ID = BigInt(PROP_TIMESCALE);
const PROP_TIMESTAMP_ID = BigInt(PROP_TIMESTAMP);
const PROP_TIMESTAMP_DRAFT03_ID = BigInt(PROP_TIMESTAMP_DRAFT03);
const U64_MAX = 2n ** 64n - 1n;

/**
 * Decode one LOC frame. Throws on malformed input, a missing or repeated timestamp, a repeated
 * timescale, or either one above `Number.MAX_SAFE_INTEGER`.
 */
export function decode(buf: Uint8Array): Frame {
	const [propsLen, afterLen] = Varint.decode(buf);
	if (afterLen.byteLength < propsLen) {
		throw new Error("loc: properties_length exceeds frame size");
	}
	const payload = afterLen.subarray(propsLen);

	let timestamp: number | undefined;
	let timescale: Time.Timescale | undefined;
	// Type ids are 62-bit varints accumulating as a u64, so a high unknown id is skipped exactly.
	let prevType = 0n;
	let cursor = afterLen.subarray(0, propsLen);

	while (cursor.byteLength > 0) {
		const [delta, afterDelta] = Varint.decodeBigInt(cursor);
		const abs = prevType + delta;
		if (abs > U64_MAX) throw new Error("loc: property type exceeds 64 bits");
		prevType = abs;
		cursor = afterDelta;

		if (abs === PROP_TIMESTAMP_ID || abs === PROP_TIMESTAMP_DRAFT03_ID) {
			if (timestamp !== undefined) throw new Error("loc: repeated timestamp property");
			[timestamp, cursor] = Varint.decode(cursor);
		} else if (abs === PROP_TIMESCALE_ID) {
			if (timescale !== undefined) throw new Error("loc: repeated timescale property");
			let value: number;
			[value, cursor] = Varint.decode(cursor);
			// A zero timescale would divide by zero.
			if (value === 0) throw new Error("loc: timescale property must be non-zero");
			timescale = Time.Timescale(value);
		} else if (abs % 2n === 0n) {
			// An unknown varint property may use all 62 bits, which a number can't hold; skip it.
			cursor = Varint.decodeBigInt(cursor)[1];
		} else {
			const [len, afterLenInner] = Varint.decode(cursor);
			if (afterLenInner.byteLength < len) {
				throw new Error("loc: property length exceeds remaining bytes");
			}
			cursor = afterLenInner.subarray(len);
		}
	}

	if (timestamp === undefined) {
		throw new Error("loc: frame missing required timestamp property");
	}

	return timescale === undefined ? { timestamp, payload } : { timestamp, timescale, payload };
}

/**
 * Encode one LOC frame: its 0x10 Timestamp property, preceded by a 0x08 Timescale property when
 * `timescale` is set. Throws a `RangeError` for a timestamp {@link decode} could not read back.
 */
export function encode(frame: Frame): Uint8Array {
	if (!Number.isSafeInteger(frame.timestamp) || frame.timestamp < 0) {
		throw new RangeError(`loc: timestamp must be a nonnegative safe integer: ${frame.timestamp}`);
	}
	// Properties are delta-encoded in ascending type order.
	const props: Uint8Array[] = [];
	let prevType = 0;
	if (frame.timescale !== undefined) {
		props.push(Varint.encode(PROP_TIMESCALE), Varint.encode(frame.timescale));
		prevType = PROP_TIMESCALE;
	}
	props.push(Varint.encode(PROP_TIMESTAMP - prevType), Varint.encode(frame.timestamp));

	const propsLen = props.reduce((n, part) => n + part.byteLength, 0);
	const parts = [Varint.encode(propsLen), ...props, frame.payload];
	const out = new Uint8Array(parts.reduce((n, part) => n + part.byteLength, 0));
	let offset = 0;
	for (const part of parts) {
		out.set(part, offset);
		offset += part.byteLength;
	}
	return out;
}
