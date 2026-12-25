/**
 * A JWK Set: a bag of keys, selected per token by its `kid` header.
 *
 * The counterpart of the Rust `moq-auth` crate's `KeySet`, and wire-compatible with
 * it (RFC 7517 section 5).
 *
 * @module
 */

import * as jose from "jose";
import * as z from "zod/mini";
import type { Claims, ClaimsInput } from "./claims.ts";
import * as Json from "./json.ts";
import { Key, KeySchema, type PublicKey } from "./key.ts";
import { boundToken } from "./wire.ts";

/**
 * A JWK Set.
 *
 * See {@link https://datatracker.ietf.org/doc/html/rfc7517#section-5 | RFC 7517, section 5}.
 */
export const KeySetSchema = z
	.object({
		/** The keys in the set, in preference order. */
		keys: z.array(KeySchema),
	})
	.check(
		// A token selects its key by `kid`, so two keys sharing one would make the
		// verifying key depend on the order the set happens to list them in.
		z.refine(
			({ keys }) => {
				const kids = keys.flatMap((key) => (key.kid === undefined ? [] : [key.kid]));
				return new Set(kids).size === kids.length;
			},
			{ message: "duplicate kid" },
		),
	);

/** A set of keys, each optionally identified by a `kid`. */
export type KeySet = z.infer<typeof KeySetSchema>;

/** A set of keys with no private material, safe to publish as a JWKS endpoint. */
export interface PublicKeySet {
	/** The public keys in the set, in preference order. */
	keys: PublicKey[];
}

/** Parse a JWK Set from JSON. Throws when the JSON or any key in it is invalid. */
function parse(jwks: string): KeySet {
	let data: unknown;
	try {
		data = Json.parse(jwks);
	} catch (error) {
		throw new Error(`Failed to parse JWKS: ${error instanceof Error ? error.message : "invalid JSON"}`);
	}

	try {
		return KeySetSchema.parse(data);
	} catch (error) {
		throw new Error(`Failed to validate JWKS: ${error instanceof Error ? error.message : "unknown error"}`);
	}
}

/** A set of `keys`, throwing when two share a `kid`. */
function create(keys: Key[]): KeySet {
	const result = KeySetSchema.safeParse({ keys });
	if (!result.success) throw new Error(`Invalid key set: ${result.error.message}`);
	return result.data;
}

/** Strip the private material from every key in the set. Throws on a symmetric (oct) key, which has no public half, and on a key that cannot verify. */
function toPublic(set: KeySet): PublicKeySet {
	return { keys: set.keys.map(Key.public) };
}

/** The key with the given `kid`, or undefined when the set has no such key. */
function find(set: KeySet, kid: string): Key | undefined {
	return set.keys.find((key) => key.kid === kid);
}

/**
 * Sign the claims with the first key that permits signing and contains signing material. A set of
 * several keys signs only with one that has a `kid`, since it verifies only a token naming one.
 */
async function sign(set: KeySet, claims: ClaimsInput): Promise<string> {
	const multiple = set.keys.length > 1;
	const key = set.keys.find(
		(key) =>
			key.key_ops.includes("sign") &&
			(key.kty === "oct" || key.d !== undefined) &&
			(!multiple || key.kid !== undefined),
	);
	if (!key) throw new Error("Cannot find signing key");
	return await Key.sign(key, claims);
}

/**
 * Verify a token with the key matching its `kid` header, returning its claims.
 *
 * A token without a `kid` is accepted only when the set holds exactly one key and that key has no `kid`.
 */
async function verify(set: KeySet, token: string): Promise<Claims> {
	boundToken(token);
	let kid: string | undefined;
	try {
		kid = jose.decodeProtectedHeader(token).kid;
	} catch {
		throw new Error("Failed to decode token header");
	}

	let key: Key | undefined;
	if (kid !== undefined) {
		key = find(set, kid);
		if (!key) throw new Error(`Cannot find key with kid ${kid}`);
	} else if (set.keys.length === 1) {
		// No kid to match on, but there's only one key it could be.
		key = set.keys[0];
	} else {
		throw new Error("Missing kid in JWT header");
	}

	return await Key.verify(key, token);
}

/**
 * Parse, sign, and verify with a JWK Set.
 *
 * The counterpart of the Rust `moq-auth` crate's `KeySet`.
 */
export const KeySet = {
	/** Parse a JWK Set from JSON. Throws when the JSON or any key in it is invalid. */
	parse,
	/** A set of `keys`, throwing when two share a `kid`, as Rust's `KeySet::new`. */
	new: create,
	/** Strip the private material from every key in the set. Throws on a symmetric (oct) key, which has no public half, and on a key that cannot verify. */
	public: toPublic,
	/** The key with the given `kid`, or undefined when the set has no such key. */
	find,
	/** Sign the claims with the first key that can sign, one with a `kid` when the set holds several. */
	sign,
	/** Verify a token with the key matching its `kid` header, returning its claims. */
	verify,
};
