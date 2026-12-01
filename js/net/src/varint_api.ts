/**
 * QUIC varint encoding and decoding (RFC 9000 Section 16). The public surface of `varint.ts`, leaving its package-internal helpers out.
 *
 * @module
 */
export {
	decode,
	decodeBigInt,
	encode,
} from "./varint.ts";
