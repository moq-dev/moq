import * as z from "zod/mini";

/**
 * Branded type for 8-bit unsigned integers (0-255)
 */
export const u8Schema: z.ZodMiniType<U8, number> = z.number().check(z.int(), z.nonnegative(), z.lte(255)).brand("u8");

/** Branded 8-bit unsigned integer (0-255). */
export type U8 = number & z.core.$brand<"u8">;

/**
 * Branded type for 53-bit unsigned integers (JavaScript's MAX_SAFE_INTEGER)
 * This represents the maximum safe integer in JavaScript (2^53 - 1)
 */
export const u53Schema: z.ZodMiniType<U53, number> = z
	.number()
	.check(z.int(), z.nonnegative(), z.lte(Number.MAX_SAFE_INTEGER))
	.brand("u53");

/** Branded unsigned integer up to JavaScript's MAX_SAFE_INTEGER (2^53 - 1). */
export type U53 = number & z.core.$brand<"u53">;

/**
 * Branded type for nonzero 53-bit unsigned integers: a timescale, which zero cannot express.
 */
export const nonzeroU53Schema: z.ZodMiniType<U53, number> = z
	.number()
	.check(z.int(), z.positive(), z.lte(Number.MAX_SAFE_INTEGER))
	.brand("u53");

/**
 * Convenience function to create a u8 value
 */
export function u8(value: number): U8 {
	return u8Schema.parse(value);
}

/**
 * Convenience function to create a u53 value
 */
export function u53(value: number): U53 {
	return u53Schema.parse(value);
}
