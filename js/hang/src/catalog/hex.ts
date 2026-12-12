import * as z from "zod/mini";

/**
 * A hex-encoded byte string, the catalog's encoding for WebCodecs `Uint8Array` fields.
 *
 * Validated on both publish and consume so a wrongly encoded value (base64, the encoding the CMAF
 * `init` field uses, is the easy mistake) fails against the publisher that produced it instead of
 * against every consumer.
 */
export const hexSchema: z.ZodMiniType<Hex, string> = z.string().check(z.regex(/^([0-9a-fA-F]{2})*$/, "expected hex"));

/** A hex-encoded byte string. Decode with {@link Hex.toBytes}. */
export type Hex = string;

const HEX = /^[0-9a-fA-F]*$/;

/**
 * Decode a hex string (with optional `0x` prefix) into bytes.
 *
 * Throws on anything that isn't hex. Catalog binary fields (`description`) are hex while the CMAF
 * `init` segment is base64, so a base64 value reaches this often enough to be worth rejecting
 * loudly: `parseInt` stops at the first bad character rather than failing, so `"AU"` would decode
 * to `0x0a` and hand the decoder a plausible-looking buffer of garbage.
 */
function toBytes(hex: string): Uint8Array<ArrayBuffer> {
	hex = hex.startsWith("0x") ? hex.slice(2) : hex;
	if (hex.length % 2) {
		throw new Error("invalid hex string length");
	}
	if (!HEX.test(hex)) {
		const index = hex.search(/[^0-9a-fA-F]/);
		throw new Error(`invalid hex character '${hex[index]}' at position ${index}`);
	}

	const bytes = new Uint8Array(hex.length / 2);
	for (let i = 0; i < bytes.length; i++) {
		bytes[i] = Number.parseInt(hex.slice(i * 2, i * 2 + 2), 16);
	}

	return bytes;
}

/** Encode bytes as a lowercase hex string. */
function fromBytes(bytes: Uint8Array): Hex {
	return Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
}

/** Hex encoding and decoding for the catalog's byte fields, such as `description`. */
export const Hex = { toBytes, fromBytes };
