import { UnsafeInteger } from "./u64.ts";

const MAX_SAFE_INTEGER = BigInt(Number.MAX_SAFE_INTEGER);

/** Convert an unsigned integer to a model number, refusing it before any rounding. */
export function toNumber(value: bigint): number {
	if (value < 0n) throw new RangeError("negative unsigned integer");
	if (value > MAX_SAFE_INTEGER) throw new UnsafeInteger(`integer outside the safe number range: ${value}`);
	return Number(value);
}
