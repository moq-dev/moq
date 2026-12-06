/**
 * A typed failure code from draft-lcurley-moq-e2ee.
 *
 * - `invalid_secret`: the secret is not 32 bytes, or not a nonextractable HKDF key with `deriveBits`.
 * - `profile`: the credential names a profile this package does not implement.
 * - `identity`: an integer is outside the profile bounds, a `bytes` field exceeds 65535, an
 *   instance is not a named identity, or a physical name does not parse.
 * - `reuse`: encrypting at a group start or datagram timestamp this generation already allocated
 *   for that name.
 * - `oversize`: plaintext plus tag exceeds the transport payload limit, or a ciphertext is shorter
 *   than the tag or larger than that limit.
 * - `authentication`: AEAD open failed, including relocation across any identity field, or a
 *   physical name does not open under its generation.
 */
export type Code = "invalid_secret" | "profile" | "identity" | "reuse" | "oversize" | "authentication";

/** A profile failure; the message is the {@link Code}, and never carries secrets, keys, or plaintext. */
export class Failure extends Error {
	/** The draft's typed failure code. */
	readonly code: Code;

	/** Build a failure for `code`. */
	constructor(code: Code) {
		super(code);
		this.name = "Failure";
		this.code = code;
	}
}
