import type { U53 } from "./integers.ts";

/** The default units per second for a rendition presentation window. */
export const DEFAULT_TIMESCALE = 1000;

/** A media-clock timestamp expressed in `timescale` units. */
export type WindowTimestamp = {
	/** The timestamp value in `timescale` units. */
	value: number;
	/** The number of timestamp units per second. */
	timescale: number;
};

/** Whether a rendition's half-open presentation window covers `timestamp`. */
export function contains(
	config: {
		/** Inclusive presentation start in `timescale` units. */
		start?: U53;
		/** Exclusive presentation end in `timescale` units. */
		end?: U53;
		/** Presentation-window units per second. Defaults to milliseconds. */
		timescale?: number;
	},
	timestamp: WindowTimestamp,
): boolean {
	const scale = config.timescale ?? DEFAULT_TIMESCALE;
	if (!Number.isSafeInteger(scale) || scale <= 0) return false;
	// Callers commonly derive the playhead from a fractional clock value. Keep that fraction when
	// comparing across timescales, while rejecting values that cannot be represented safely.
	if (!Number.isFinite(timestamp.value) || timestamp.value < 0) return false;
	if (!Number.isSafeInteger(timestamp.timescale) || timestamp.timescale <= 0) return false;
	// Endpoints are integers and scale < 2^53, so values below 2^-53 are
	// indistinguishable from zero here. Every larger fractional double has at
	// most 53 + 52 binary places. Clear those before multiplying either side.
	const denominator = Number.isInteger(timestamp.value) ? 1 : 2 ** 105;
	const value = BigInt(Math.trunc(timestamp.value * denominator)) * BigInt(scale);
	const unit = BigInt(timestamp.timescale) * BigInt(denominator);
	if (config.start !== undefined && value < BigInt(config.start) * unit) return false;
	return config.end === undefined || value < BigInt(config.end) * unit;
}

/** Convert one window endpoint to the shared media clock in microseconds. */
export function micros(value: U53 | undefined, timescale = DEFAULT_TIMESCALE): number | undefined {
	if (value === undefined) return undefined;
	if (!Number.isSafeInteger(timescale) || timescale <= 0) throw new RangeError("timescale must be positive");
	const numerator = BigInt(value) * 1_000_000n;
	const denominator = BigInt(timescale);
	const rounded = (numerator + denominator - 1n) / denominator;
	const result = Number(rounded);
	if (!Number.isFinite(result)) throw new RangeError("window endpoint is too large");
	return result;
}
