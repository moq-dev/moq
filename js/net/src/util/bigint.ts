import { UnsafeInteger } from "./u64.ts";

const MAX_SAFE_INTEGER = BigInt(Number.MAX_SAFE_INTEGER);

/** The largest unsigned 64-bit integer. */
export const MAX_U64 = 0xffff_ffff_ffff_ffffn;

/** Add two unsigned integers, refusing a sum past 64 bits like Rust's `checked_add`. */
export function addU64(a: bigint, b: bigint): bigint {
	const sum = a + b;
	if (sum > MAX_U64) throw new RangeError(`integer exceeds 64 bits: ${sum}`);
	return sum;
}

/** Convert an unsigned integer to a model number, refusing it before any rounding. */
export function toNumber(value: bigint): number {
	if (value < 0n) throw new RangeError("negative unsigned integer");
	if (value > MAX_SAFE_INTEGER) throw new UnsafeInteger(`integer outside the safe number range: ${value}`);
	return Number(value);
}
