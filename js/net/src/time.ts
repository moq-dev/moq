/**
 * {@link Timescale} and {@link Timestamp} for presentation timing.
 *
 * Durations and instants live in `@moq/clock`.
 *
 * @module
 */
import { type Duration, Instant, type Wall } from "@moq/clock";
import { StreamCode, Stream as StreamError } from "./error.ts";
import { toNumber } from "./util/bigint.ts";

/** Units per second for a {@link Timestamp}'s value, e.g. `1000` for milliseconds. */
export type Timescale = number & {
	/** Brands the number, so a plain number is not accepted as a timescale. */
	readonly _brand: "timescale";
};

/**
 * Named timescales and a checked constructor.
 *
 * Units per second must be a safe integer ≥ 1. JavaScript numbers are exact only
 * through `Number.MAX_SAFE_INTEGER` (`2^53 - 1`); the wire varint range goes
 * to `2^62 - 1`, which Rust accepts and this constructor refuses.
 */
export const Timescale = Object.assign(
	(unitsPerSecond: number): Timescale => {
		if (!Number.isSafeInteger(unitsPerSecond) || unitsPerSecond <= 0) {
			throw new RangeError(`invalid timescale: ${unitsPerSecond}`);
		}
		return unitsPerSecond as Timescale;
	},
	{
		/** One unit per second. */
		SECOND: 1 as Timescale,
		/** 1,000 units per second. */
		MILLI: 1_000 as Timescale,
		/** 1,000,000 units per second. */
		MICRO: 1_000_000 as Timescale,
		/** 1,000,000,000 units per second. */
		NANO: 1_000_000_000 as Timescale,
	},
);

function assertTimestampValue(value: number): void {
	if (!Number.isFinite(value) || value < 0 || value > Number.MAX_SAFE_INTEGER) {
		throw new RangeError(`invalid timestamp: ${value}`);
	}
}

/**
 * A presentation timestamp: a raw value in a given {@link Timescale}, or a scale-less track's
 * group key.
 *
 * Mirrors the Rust `Timestamp`. Unlike a `@moq/clock` `Duration` it carries its
 * own scale, so a track can pick its units and conversions can't silently mix them up.
 *
 * A scaled value must be finite and in `[0, Number.MAX_SAFE_INTEGER]`. Fractions are allowed
 * ({@link Timestamp.fromInstant}, scale conversion). Encoding rounds down to an integer at the
 * track timescale, as the Rust `Timestamp::convert` does. Integer timestamps are exact through `2^53 - 1` units; this package
 * does not use BigInt for timestamps. {@link Timestamp.as} also refuses a converted
 * value that leaves that range, so a legal source timestamp cannot become an unencodable
 * wire timestamp after a scale change.
 *
 * A scale-less track has no time: each frame's timestamp is {@link Timestamp.unscaled}, whose
 * {@link value} is its group's key and whose {@link scale} is `undefined`, as Rust's
 * `Timestamp::unscaled(key)`. A key past `Number.MAX_SAFE_INTEGER` is refused, so such a group's
 * frames cannot be read here. Anything that needs a scale ({@link as}, {@link asMillis},
 * {@link asMicros}) throws a `RangeError` on one, and {@link isBefore} orders it against no
 * scaled timestamp.
 */
export class Timestamp {
	/** The raw value in `scale` units, or an unscaled timestamp's group key. */
	readonly value: number;
	/** Units per second the {@link value} is measured in, or `undefined` when unscaled. */
	readonly scale: Timescale | undefined;

	/** Build a timestamp of `value` units at `scale`. */
	constructor(value: number, scale: Timescale) {
		assertTimestampValue(value);
		this.value = value;
		this.scale = Timescale(scale);
	}

	/**
	 * A scale-less track's timestamp: `key` is its group's key (or a datagram's key), with no
	 * time. Throws a `RangeError` past `Number.MAX_SAFE_INTEGER`, which a `number` cannot hold.
	 */
	static unscaled(key: bigint | number): Timestamp {
		if (typeof key === "bigint") {
			if (key < 0n || key > BigInt(Number.MAX_SAFE_INTEGER))
				throw new RangeError(`invalid timestamp key: ${key}`);
			key = Number(key);
		}
		if (!Number.isSafeInteger(key) || key < 0) throw new RangeError(`invalid timestamp key: ${key}`);
		const timestamp = new Timestamp(key, Timescale.SECOND);
		// Set here rather than through the constructor, so `new Timestamp` only ever builds a scaled one.
		(timestamp as { scale: Timescale | undefined }).scale = undefined;
		return timestamp;
	}

	/** Monotonic milliseconds since `Instant.ZERO` on the instant's clock. */
	static fromInstant(instant: Instant): Timestamp {
		return Timestamp.fromDuration(instant.since(Instant.ZERO));
	}

	/** Milliseconds elapsed since an origin chosen by the caller. */
	static fromDuration(duration: Duration): Timestamp {
		return Timestamp.fromMillis(duration.asMillis());
	}

	/** Wall-clock milliseconds since the Unix epoch. */
	static fromWall(wall: Wall): Timestamp {
		return Timestamp.fromMillis(wall.asUnixMillis());
	}

	/** A timestamp of `secs` seconds. */
	static fromSecs(secs: number): Timestamp {
		return new Timestamp(secs, Timescale.SECOND);
	}

	/** A timestamp of `ms` milliseconds. */
	static fromMillis(ms: number): Timestamp {
		return new Timestamp(ms, Timescale.MILLI);
	}

	/** A timestamp of `us` microseconds. */
	static fromMicros(us: number): Timestamp {
		return new Timestamp(us, Timescale.MICRO);
	}

	/** A timestamp of `ns` nanoseconds. */
	static fromNanos(ns: number): Timestamp {
		return new Timestamp(ns, Timescale.NANO);
	}

	/**
	 * This timestamp's value re-expressed at `scale`; throws a `RangeError` if it is unscaled or
	 * the result is not in the safe range.
	 */
	as(scale: Timescale): number {
		const dest = Timescale(scale);
		const from = scaled(this);
		const converted = dest === from ? this.value : (this.value * dest) / from;
		assertTimestampValue(converted);
		return converted;
	}

	/** The value in seconds; throws a `RangeError` if it is unscaled. */
	asSecs(): number {
		return this.as(Timescale.SECOND);
	}

	/** The value in milliseconds; throws a `RangeError` if it is unscaled. */
	asMillis(): number {
		return this.as(Timescale.MILLI);
	}

	/** The value in microseconds; throws a `RangeError` if it is unscaled. */
	asMicros(): number {
		return this.as(Timescale.MICRO);
	}

	/** The value in nanoseconds; throws a `RangeError` if it is unscaled or past the safe range. */
	asNanos(): number {
		return this.as(Timescale.NANO);
	}

	/**
	 * Whether this presents before `other`, whatever their scales. Two unscaled timestamps order
	 * by key; a scaled and an unscaled one don't order, so neither is before the other.
	 */
	isBefore(other: Timestamp): boolean {
		if (this.scale === undefined || other.scale === undefined) {
			return this.scale === other.scale && this.value < other.value;
		}
		if (this.scale === other.scale) return this.value < other.value;
		// Cross-scale products can pass 2^53, so they are compared exactly in BigInt, as Rust does in u128.
		const [ma, ea] = binary(this.value);
		const [mb, eb] = binary(other.value);
		const e = Math.min(ea, eb);
		return (ma * BigInt(scaled(other))) << BigInt(ea - e) < (mb * BigInt(scaled(this))) << BigInt(eb - e);
	}
}

/**
 * A received frame's timestamp: the one its wire carried, or on a scale-less track, which
 * carries none, {@link Timestamp.unscaled} at its group's `key` (a datagram's key). A key past
 * `Number.MAX_SAFE_INTEGER` is a valid group this side cannot hold, so it fails only that
 * stream, with `NotSupported`. Mirrors Rust's `Timestamp::received`.
 *
 * @internal
 */
export function received(timestamp: Timestamp | undefined, key: bigint): Timestamp {
	if (timestamp) return timestamp;
	if (key > BigInt(Number.MAX_SAFE_INTEGER)) {
		throw new StreamError(StreamCode.NotSupported, { message: `no unscaled timestamp holds key ${key}` });
	}
	return Timestamp.unscaled(key);
}

// `timestamp`'s scale, or a `RangeError` when unscaled: a group key has no time to convert.
function scaled(timestamp: Timestamp): Timescale {
	if (timestamp.scale === undefined) throw new RangeError("an unscaled timestamp has no time");
	return timestamp.scale;
}

/**
 * `timestamp`'s value at `scale`, rounded down exactly, as Rust's integer `Timestamp::convert`.
 *
 * A double is a dyadic rational, so the conversion runs in BigInt with no rounding before the
 * floor: an aligned value keeps it (4611686021000000 ns is 4611686021 ms, where `as` gives
 * 4611686020.999999), and one instant gives one result whatever scale it came from. Throws a
 * `RangeError` past the safe integer range, or for an unscaled timestamp.
 *
 * @internal
 */
export function floorAt(timestamp: Timestamp, scale: Timescale): number {
	const from = scaled(timestamp);
	if (from === scale) return Math.floor(timestamp.value);
	const [mantissa, exponent] = binary(timestamp.value);
	return toNumber((mantissa * BigInt(scale)) / (BigInt(from) << BigInt(-exponent)));
}

// A finite, non-negative `value` exactly as `mantissa * 2^exponent`. Doubling is exact, so
// a fraction becomes an integer within its binary digits.
function binary(value: number): [bigint, number] {
	let exponent = 0;
	while (!Number.isInteger(value)) {
		value *= 2;
		exponent--;
	}
	return [BigInt(value), exponent];
}
