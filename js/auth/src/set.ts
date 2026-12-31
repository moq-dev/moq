/**
 * A JWK Set: a bag of keys, selected per token by its `kid` header.
 *
 * The counterpart of the Rust `moq-auth` crate's `VerifyingSet`, and wire-compatible with
 * it (RFC 7517 section 5).
 *
 * @module
 */

import * as z from "zod/mini";
import type { Claims } from "./claims.ts";
import { protectedHeader } from "./header.ts";
import * as Json from "./json.ts";
import { Jwk, JwkSchema, type VerifyingKey } from "./key.ts";
import { boundToken } from "./wire.ts";

const JwksSchema = z.object({ keys: z.array(JwkSchema) }).check(
	z.refine(
		({ keys }) => {
			const kids = keys.flatMap((key) => (key.kid === undefined ? [] : [key.kid]));
			return new Set(kids).size === kids.length;
		},
		{ message: "duplicate kid" },
	),
);
/** A verification-only set of imported keys selected by JWT `kid`. */
export class VerifyingSet {
	/** Keys in JWKS order. */
	readonly keys: readonly VerifyingKey[];
	readonly #kids: ReadonlyMap<string, VerifyingKey>;

	constructor(keys: readonly VerifyingKey[]) {
		const byKid = new Map<string, VerifyingKey>();
		for (const key of keys) {
			if (key.kid !== undefined && byKid.has(key.kid)) throw new Error(`duplicate kid ${key.kid}`);
			if (key.kid !== undefined) byKid.set(key.kid, key);
		}
		this.keys = Object.freeze([...keys]);
		this.#kids = byKid;
	}
	/** Construct a verification set, refusing duplicate IDs. */
	static new(keys: readonly VerifyingKey[]): VerifyingSet {
		return new VerifyingSet(keys);
	}
	/** Parse and eagerly import a JWKS. */
	static async parse(jwks: string): Promise<VerifyingSet> {
		let data: unknown;
		try {
			data = Json.parse(jwks);
		} catch (error) {
			throw new Error(`Failed to parse JWKS: ${error instanceof Error ? error.message : "invalid JSON"}`);
		}
		let keys: Jwk[];
		try {
			keys = JwksSchema.parse(data).keys;
		} catch (error) {
			throw new Error(`Failed to validate JWKS: ${error instanceof Error ? error.message : "unknown error"}`);
		}
		return new VerifyingSet(await Promise.all(keys.map(Jwk.intoVerifying)));
	}
	/** Find a key by ID. */
	find(kid: string): VerifyingKey | undefined {
		return this.#kids.get(kid);
	}
	/** Verify a token using its matching key. */
	async verify(token: string): Promise<Claims> {
		boundToken(token);
		let kid: string | undefined;
		try {
			const header = protectedHeader(token);
			if (typeof header.alg !== "string") throw new Error("missing alg");
			kid = typeof header.kid === "string" ? header.kid : undefined;
		} catch {
			throw new Error("Failed to decode token header");
		}
		const key = kid === undefined ? (this.keys.length === 1 ? this.keys[0] : undefined) : this.find(kid);
		if (!key) throw new Error(kid === undefined ? "Missing kid in JWT header" : `Cannot find key with kid ${kid}`);
		return await key.verify(token);
	}
	/** Export a public JWKS. An HMAC secret has no public half. */
	// fallow-ignore-next-line unused-class-member
	public(): {
		/** Public JWKs in set order. */
		keys: Jwk[];
	} {
		return { keys: this.keys.map((key) => Jwk.public(key.toJwk())) };
	}
}
