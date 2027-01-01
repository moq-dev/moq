import { wall } from "@moq/clock";
import * as jose from "jose";
import * as z from "zod/mini";
import { type Algorithm, AlgorithmSchema } from "./algorithm.ts";
import { type Claims, ClaimsFieldsSchema, type ClaimsInput, ClaimsSchema, Scope, ScopeSchema } from "./claims.ts";
import { protectedHeader } from "./header.ts";
import * as Json from "./json.ts";
import * as Path from "./path.ts";
import type { Shape } from "./shape.ts";
import { boundToken, encodeClaims } from "./wire.ts";

/**
 * A validated key identifier (kid). At most 128 alphanumeric, hyphen, or underscore characters.
 */
export const KeyIdSchema: z.ZodMiniType<KeyId, KeyId> = z.string().check(
	z.maxLength(128),
	z.refine((value) => /^[A-Za-z0-9_-]+$/.test(value), {
		message: "Key ID must contain only alphanumeric characters, hyphens, and underscores",
	}),
);
/** A value parsed by {@link KeyIdSchema}. */
export type KeyId = string;

/**
 * What a key may be used for: signing tokens, verifying them, or both.
 */
export const OperationSchema: z.ZodMiniType<Operation, Operation> = z.enum(["sign", "verify"]);
/** A value parsed by {@link OperationSchema}. */
export type Operation = "sign" | "verify";

const MIN_HMAC_SECRET_BYTES = 32;
const HMAC_ALGORITHMS: ReadonlySet<Algorithm> = new Set(["HS256", "HS384", "HS512"]);
const RSA_ALGORITHMS: ReadonlySet<Algorithm> = new Set(["RS256", "RS384", "RS512", "PS256", "PS384", "PS512"]);
const EC_ALGORITHM_TO_CURVE: Record<"ES256" | "ES384", "P-256" | "P-384"> = {
	ES256: "P-256",
	ES384: "P-384",
};

const Base64FieldSchema = z.string().check(
	z.minLength(1),
	z.refine((value) => decodeBase64url(value, true) !== null, {
		message: "Field must be valid base64url data",
	}),
);

const BaseKeySchema = z.object({
	alg: AlgorithmSchema,
	key_ops: z._default(z.array(OperationSchema).check(z.minLength(1)), ["sign", "verify"]),
	kid: z.optional(KeyIdSchema),
	scope: z.optional(ScopeSchema),
} satisfies Shape<Omit<Jwk, "kty">>);

const OctKeySchema = z.extend(BaseKeySchema, {
	kty: z.literal("oct"),
	k: Base64FieldSchema,
});

const RsaKeySchema = z
	.extend(BaseKeySchema, {
		kty: z.literal("RSA"),
		n: Base64FieldSchema,
		e: Base64FieldSchema,
		d: z.optional(Base64FieldSchema),
		p: z.optional(Base64FieldSchema),
		q: z.optional(Base64FieldSchema),
		dp: z.optional(Base64FieldSchema),
		dq: z.optional(Base64FieldSchema),
		qi: z.optional(Base64FieldSchema),
		oth: z.optional(z.never()),
	})
	.check(
		z.superRefine((data, ctx) => {
			// The RFC requires only d, the others are only required as soon as one is present
			// https://datatracker.ietf.org/doc/html/rfc7518#section-6.3.2
			// But WebCrypto requires all parameters to be present for private keys
			const privFields = ["d", "p", "q", "dp", "dq", "qi"] as const;

			const present = privFields.filter((f) => data[f] !== undefined);

			if (present.length > 0 && present.length < privFields.length) {
				ctx.addIssue({
					code: "custom",
					message: "If any private RSA fields are present, all private RSA fields must be present.",
				});
			}
		}),
	);

const EcKeySchema = z.extend(BaseKeySchema, {
	kty: z.literal("EC"),
	crv: z.enum(["P-256", "P-384"]),
	x: Base64FieldSchema,
	y: Base64FieldSchema,
	d: z.optional(Base64FieldSchema),
});

const OkpKeySchema = z.extend(BaseKeySchema, {
	kty: z.literal("OKP"),
	crv: z.literal("Ed25519"),
	x: Base64FieldSchema,
	d: z.optional(Base64FieldSchema),
});

/** A JSON Web Key of any supported type: oct, RSA, EC, or OKP, with an algorithm and curve its type supports. */
export const JwkSchema: z.ZodMiniType<Jwk> = z
	.discriminatedUnion("kty", [OctKeySchema, RsaKeySchema, EcKeySchema, OkpKeySchema])
	.check(
		z.superRefine((key, ctx) => {
			const message = keyIssue(key);
			if (message) ctx.addIssue({ code: "custom", message });
		}),
	);
/** A serializable JSON Web Key DTO. */
export type Jwk = {
	/** The signing algorithm, which must suit the key type. */
	alg: Algorithm;
	/** The operations the key may perform; defaults to both, since RFC 7517 leaves an omitted `key_ops` unrestricted. */
	key_ops: Operation[];
	/** The key ID, written into each token's header, which must match it on verification. */
	kid?: string | undefined;
	/** The ceiling on what tokens this key signs may grant; absent grants without bound. */
	scope?: Scope | undefined;
} & (
	| {
			/** A symmetric HMAC secret. */
			kty: "oct";
			/** The secret, at least 32 bytes. Base64url-encoded, unpadded. */
			k: string;
	  }
	| {
			/** An RSA key. */
			kty: "RSA";
			/** The modulus. Base64url-encoded, unpadded. */
			n: string;
			/** The public exponent. Base64url-encoded, unpadded. */
			e: string;
			/** The private exponent, absent on a public key. Base64url-encoded, unpadded. */
			d?: string | undefined;
			/** The first prime factor. Base64url-encoded, unpadded. */
			p?: string | undefined;
			/** The second prime factor. Base64url-encoded, unpadded. */
			q?: string | undefined;
			/** The first factor's CRT exponent. Base64url-encoded, unpadded. */
			dp?: string | undefined;
			/** The second factor's CRT exponent. Base64url-encoded, unpadded. */
			dq?: string | undefined;
			/** The first CRT coefficient. Base64url-encoded, unpadded. */
			qi?: string | undefined;
			/** Other primes for multi-prime RSA, which is unsupported, so always absent. */
			oth?: undefined;
	  }
	| {
			/** An elliptic-curve key. */
			kty: "EC";
			/** The curve, matching `alg`: P-256 for ES256, P-384 for ES384. */
			crv: "P-256" | "P-384";
			/** The public point's x coordinate. Base64url-encoded, unpadded. */
			x: string;
			/** The public point's y coordinate. Base64url-encoded, unpadded. */
			y: string;
			/** The private scalar, absent on a public key. Base64url-encoded, unpadded. */
			d?: string | undefined;
	  }
	| {
			/** An octet key pair. */
			kty: "OKP";
			/** The curve, always Ed25519. */
			crv: "Ed25519";
			/** The public key. Base64url-encoded, unpadded. */
			x: string;
			/** The private key, absent on a public key. Base64url-encoded, unpadded. */
			d?: string | undefined;
	  }
);
// An asymmetric JWK's private parameters.
const PRIVATE_FIELDS = ["d", "p", "q", "dp", "dq", "qi"] as const;

/** Derive a verify-only copy of this key, dropping the private material and sharing nothing with it. */
function toPublic(key: Jwk): Jwk {
	if (key.kty === "oct") throw new Error("Cannot derive public key from oct (symmetric) key");
	if (!key.key_ops.includes("verify")) throw new Error("Key does not support verify operation");

	// A deep copy, since the signer enforces its scope and an alias would let the copy edit it.
	const copy: Record<string, unknown> = JwkSchema.parse(key);
	for (const field of PRIVATE_FIELDS) delete copy[field];
	copy.key_ops = ["verify"];
	return copy as Jwk;
}

/** Parse a key from a string, auto-detecting JSON or base64url encoding. */
function parse(jwk: string): Jwk {
	// Trimmed as Rust's `str::trim` does, which differs from `String.trim` on U+0085 and U+FEFF.
	const trimmed = jwk.replace(/^\p{White_Space}+|\p{White_Space}+$/gu, "");

	let json = trimmed;
	if (!trimmed.startsWith("{")) {
		// Base64url encoded JSON, unpadded as both languages write it.
		const decoded = decodeBase64url(trimmed, false);
		if (!decoded) {
			throw new Error("Failed to decode JWK: invalid base64url encoding");
		}
		try {
			json = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(decoded);
		} catch {
			throw new Error("Failed to decode JWK: invalid UTF-8 after base64url decode");
		}
	}

	let data: unknown;
	try {
		data = Json.parse(json);
	} catch (error) {
		throw new Error(`Failed to parse JWK: ${error instanceof Error ? error.message : "invalid JSON"}`);
	}

	try {
		return JwkSchema.parse(data);
	} catch (error) {
		throw new Error(`Failed to validate JWK: ${error instanceof Error ? error.message : "unknown error"}`);
	}
}

/** Generate a new key for the given algorithm, identified by `kid` when given and by none otherwise. */
async function generate(algorithm: Algorithm, kid?: string): Promise<Jwk> {
	const validKid = kid === undefined ? undefined : KeyIdSchema.parse(kid);
	switch (algorithm) {
		case "HS256":
			return generateHmacKey(algorithm, 32, validKid);
		case "HS384":
			return generateHmacKey(algorithm, 48, validKid);
		case "HS512":
			return generateHmacKey(algorithm, 64, validKid);
		case "RS256":
		case "RS384":
		case "RS512":
			return generateRsaKey(algorithm, "RSASSA-PKCS1-v1_5", validKid);
		case "PS256":
		case "PS384":
		case "PS512":
			return generateRsaKey(algorithm, "RSA-PSS", validKid);
		case "ES256":
			return generateEcKey(algorithm, "P-256", validKid);
		case "ES384":
			return generateEcKey(algorithm, "P-384", validKid);
		case "EdDSA":
			return generateEdDsaKey(algorithm, validKid);
		default:
			throw new Error(`Unsupported algorithm: ${algorithm}`);
	}
}

async function generateHmacKey(alg: Algorithm, byteLength: number, kid: KeyId | undefined): Promise<Jwk> {
	const bytes = new Uint8Array(byteLength);
	crypto.getRandomValues(bytes);

	return {
		kty: "oct",
		alg,
		k: jose.base64url.encode(bytes),
		...(kid !== undefined && { kid }),
		key_ops: ["sign", "verify"],
	};
}

async function generateRsaKey(
	alg: Algorithm,
	name: "RSASSA-PKCS1-v1_5" | "RSA-PSS",
	kid: KeyId | undefined,
): Promise<Jwk> {
	const keyPair = await crypto.subtle.generateKey(
		{
			name,
			modulusLength: 2048,
			publicExponent: new Uint8Array([1, 0, 1]), // 65537
			hash: getHashForAlgorithm(alg),
		},
		true,
		["sign", "verify"],
	);

	const privateKey = "privateKey" in keyPair ? keyPair.privateKey : keyPair;
	const jwk = (await crypto.subtle.exportKey("jwk", privateKey)) as {
		kty: "RSA";
		n: string;
		e: string;
		d: string;
		p: string;
		q: string;
		dp: string;
		dq: string;
		qi: string;
	};

	return {
		kty: "RSA",
		alg,
		n: jwk.n,
		e: jwk.e,
		d: jwk.d,
		p: jwk.p,
		q: jwk.q,
		dp: jwk.dp,
		dq: jwk.dq,
		qi: jwk.qi,
		...(kid !== undefined && { kid }),
		key_ops: ["sign", "verify"],
	};
}

async function generateEcKey(
	alg: "ES256" | "ES384",
	namedCurve: "P-256" | "P-384",
	kid: KeyId | undefined,
): Promise<Jwk> {
	const keyPair = await crypto.subtle.generateKey(
		{
			name: "ECDSA",
			namedCurve,
		},
		true,
		["sign", "verify"],
	);

	const privateKey = "privateKey" in keyPair ? keyPair.privateKey : keyPair;
	const jwk = (await crypto.subtle.exportKey("jwk", privateKey)) as {
		kty: "EC";
		crv: "P-256" | "P-384";
		x: string;
		y: string;
		d: string;
	};

	return {
		kty: "EC",
		alg,
		crv: jwk.crv,
		x: jwk.x,
		y: jwk.y,
		d: jwk.d,
		...(kid !== undefined && { kid }),
		key_ops: ["sign", "verify"],
	};
}

async function generateEdDsaKey(alg: "EdDSA", kid: KeyId | undefined): Promise<Jwk> {
	const keyPair = await crypto.subtle.generateKey(
		{
			name: "Ed25519",
		},
		true,
		["sign", "verify"],
	);

	const privateKey = "privateKey" in keyPair ? keyPair.privateKey : keyPair;
	const jwk = (await crypto.subtle.exportKey("jwk", privateKey)) as {
		kty: "OKP";
		crv: "Ed25519";
		x: string;
		d: string;
	};

	return {
		kty: "OKP",
		alg,
		crv: "Ed25519",
		x: jwk.x,
		d: jwk.d,
		...(kid !== undefined && { kid }),
		key_ops: ["sign", "verify"],
	};
}

function getHashForAlgorithm(alg: Algorithm): "SHA-256" | "SHA-384" | "SHA-512" {
	if (alg.endsWith("256")) return "SHA-256";
	if (alg.endsWith("384")) return "SHA-384";
	if (alg.endsWith("512")) return "SHA-512";
	throw new Error(`Cannot determine hash for algorithm: ${alg}`);
}

/** A validated immutable key that can sign JWTs. */
export class SigningKey {
	readonly #jwk: Jwk;
	readonly #cryptoKey: CryptoKey | Uint8Array;

	private constructor(jwk: Jwk, cryptoKey: CryptoKey | Uint8Array) {
		this.#jwk = structuredClone(jwk);
		this.#cryptoKey = cryptoKey;
	}

	/** Parse and eagerly import a signing JWK. */
	static async fromJwk(jwk: Jwk): Promise<SigningKey> {
		const parsed = JwkSchema.parse(jwk);
		ensureOperationSupported(parsed, "sign");
		return new SigningKey(parsed, await importJoseKey(parsed));
	}
	/** Generate and eagerly import a signing key. */
	static async generate(algorithm: Algorithm, kid?: string): Promise<SigningKey> {
		return SigningKey.fromJwk(await generate(algorithm, kid));
	}
	/** The key identifier, when configured. */
	// fallow-ignore-next-line unused-class-member
	get kid(): KeyId | undefined {
		return this.#jwk.kid;
	}
	/** The scope, when configured. */
	get scope(): Jwk["scope"] {
		return structuredClone(this.#jwk.scope);
	}
	/** Return a cloned serializable JWK DTO. */
	toJwk(): Jwk {
		return structuredClone(this.#jwk);
	}
	/** Encode this key as base64url JSON. */
	// fallow-ignore-next-line unused-class-member
	toBase64(): string {
		return jose.base64url.encode(new TextEncoder().encode(JSON.stringify(this.#jwk)));
	}
	/** Derive a scoped signer without mutating this key. */
	withScope(scope: Jwk["scope"]): SigningKey {
		if (scope === undefined && this.#jwk.scope !== undefined)
			throw new Error("cannot remove an existing key scope");
		const jwk = structuredClone(this.#jwk);
		jwk.scope = scope === undefined ? undefined : ScopeSchema.parse(scope);
		if (jwk.scope) {
			Path.signable(jwk.scope.root);
			if (this.#jwk.scope && !Scope.allows(this.#jwk.scope, jwk.scope))
				throw new Error("Cannot widen an existing key scope");
		}
		return new SigningKey(jwk, this.#cryptoKey);
	}
	/** Sign claims with this key. */
	async sign(claims: ClaimsInput): Promise<string> {
		ensureOperationSupported(this.#jwk, "sign");
		let parsed: Claims;
		try {
			parsed = ClaimsFieldsSchema.parse(claims);
		} catch (error) {
			throw new Error(`Invalid claims: ${error instanceof Error ? error.message : "unknown error"}`);
		}
		Path.signable(parsed.root);
		ensureClaimsWithinScope(this.#jwk, parsed);
		const jwt = await new jose.SignJWT(encodeClaims(parsed))
			.setProtectedHeader({ alg: this.#jwk.alg, typ: "JWT", ...(this.#jwk.kid && { kid: this.#jwk.kid }) })
			.sign(this.#cryptoKey);
		boundToken(jwt);
		return jwt;
	}
	/** Import this key for verification. An HMAC verifier still contains the shared secret. */
	async verifying(): Promise<VerifyingKey> {
		return VerifyingKey.fromJwk(this.#jwk);
	}
}

/** A validated immutable key that can verify JWTs. */
export class VerifyingKey {
	readonly #jwk: Jwk;
	readonly #cryptoKey: CryptoKey | Uint8Array;

	private constructor(jwk: Jwk, cryptoKey: CryptoKey | Uint8Array) {
		this.#jwk = jwk;
		this.#cryptoKey = cryptoKey;
	}
	/** Parse and eagerly import a verification JWK. */
	static async fromJwk(jwk: Jwk): Promise<VerifyingKey> {
		const parsed = JwkSchema.parse(jwk);
		ensureOperationSupported(parsed, "verify");
		const publicJwk: Jwk = parsed.kty === "oct" ? { ...parsed, key_ops: ["verify"] } : toPublic(parsed);
		return new VerifyingKey(publicJwk, await importJoseKey(publicJwk));
	}
	/** The key identifier, when configured. */
	get kid(): KeyId | undefined {
		return this.#jwk.kid;
	}
	/** The scope, when configured. */
	// fallow-ignore-next-line unused-class-member
	get scope(): Jwk["scope"] {
		return structuredClone(this.#jwk.scope);
	}
	/** Return a cloned serializable JWK DTO. */
	toJwk(): Jwk {
		return structuredClone(this.#jwk);
	}
	/** Verify a token with this key. */
	async verify(token: string): Promise<Claims> {
		boundToken(token);
		const header = protectedHeader(token);
		if (header.alg !== this.#jwk.alg) throw new Error("Token alg does not match key");
		if (header.kid !== this.#jwk.kid) throw new Error("Token kid does not match key");
		const { payload } = await jose.compactVerify(token, this.#cryptoKey, {
			algorithms: [this.#jwk.alg],
		});
		let claims: Claims;
		try {
			const text = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(payload);
			claims = ClaimsSchema.parse(Json.parse(text));
		} catch (error) {
			throw new Error(
				`Failed to parse token claims: ${error instanceof Error ? error.message : "unknown error"}`,
			);
		}
		const now = wall().asUnixMillis() / 1000;
		if (claims.expires !== undefined && claims.expires <= now) throw new Error("Token has expired");
		if (claims.notBefore !== undefined && claims.notBefore > now) throw new Error("Token is not yet valid");
		ensureClaimsWithinScope(this.#jwk, claims);
		return claims;
	}
}

/** Parse, inspect, and import JSON Web Key DTOs. */
export const Jwk = {
	/** Parse a serialized JWK DTO. */
	parse,
	/** Strip private asymmetric material and leave a verify-only DTO. */
	public: toPublic,
	/** Import a DTO as a signing key. */
	intoSigning: SigningKey.fromJwk,
	/** Import a DTO as a verification key. */
	intoVerifying: VerifyingKey.fromJwk,
};

function ensureClaimsWithinScope(key: Jwk, claims: Claims): void {
	if (key.scope && !Scope.allows(key.scope, claims)) {
		throw new Error("Token capabilities exceed the key scope");
	}
}

/** Why the key's algorithm, curve, or secret can never work, or undefined when it can. */
function keyIssue(key: Jwk): string | undefined {
	switch (key.kty) {
		case "oct": {
			if (!HMAC_ALGORITHMS.has(key.alg)) return `Algorithm ${key.alg} is incompatible with oct keys`;
			const secret = decodeBase64url(key.k, true);
			if (!secret || secret.byteLength < MIN_HMAC_SECRET_BYTES) {
				return `Secret must be at least ${MIN_HMAC_SECRET_BYTES} bytes when decoded`;
			}
			return;
		}
		case "RSA":
			if (!RSA_ALGORITHMS.has(key.alg)) return `Algorithm ${key.alg} is incompatible with RSA keys`;
			return;
		case "EC": {
			if (!isEcAlgorithm(key.alg)) return `Algorithm ${key.alg} is incompatible with EC keys`;
			const expectedCurve = EC_ALGORITHM_TO_CURVE[key.alg];
			if (key.crv !== expectedCurve) return `Algorithm ${key.alg} requires curve ${expectedCurve}`;
			const length = key.crv === "P-256" ? 32 : 48;
			if (
				decodeBase64url(key.x, true)?.byteLength !== length ||
				decodeBase64url(key.y, true)?.byteLength !== length
			) {
				return `Coordinates must be ${length} bytes for ${key.crv}`;
			}
			return;
		}
		case "OKP":
			if (key.alg !== "EdDSA") return `Algorithm ${key.alg} is incompatible with OKP keys`;
			return;
	}
}

function ensureOperationSupported(key: Jwk, operation: Operation): void {
	if (!key.key_ops.includes(operation)) {
		throw new Error(`Key does not support ${operation} operation`);
	}

	if (operation === "sign") {
		ensurePrivateMaterial(key);
	}
}

function ensurePrivateMaterial(key: Jwk): void {
	switch (key.kty) {
		case "oct":
			return; // JwkSchema already checked the secret
		case "RSA":
			if (!key.d) {
				throw new Error("RSA key is missing the private exponent required for signing");
			}
			return;
		case "EC":
			if (!key.d) {
				throw new Error("EC key is missing the private scalar required for signing");
			}
			return;
		case "OKP":
			if (!key.d) {
				throw new Error("OKP key is missing the private scalar required for signing");
			}
			return;
	}
}

function isEcAlgorithm(alg: Algorithm): alg is "ES256" | "ES384" {
	return alg === "ES256" || alg === "ES384";
}

function importJoseKey(key: Jwk) {
	// key_ops was checked on import. WebCrypto chooses the usage from the key material.
	const { key_ops: _, ...jwk } = key;
	return jose.importJWK(jwk, key.alg);
}

const BASE64URL = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/**
 * Decode base64url exactly as `moq-auth` does, or return null: unpadded, or with canonical
 * padding when `padded` allows it, never empty, and with no whitespace, standard-alphabet
 * characters, or nonzero trailing bits.
 */
function decodeBase64url(value: string, padded: boolean): Uint8Array | null {
	const body = padded && value.length % 4 === 0 ? value.replace(/==?$/, "") : value;
	if (!/^[A-Za-z0-9_-]+$/.test(body) || body.length % 4 === 1) return null;

	// The last character's low bits fall past the final byte, so a canonical encoding zeroes them.
	const spare = [0, 0, 0b1111, 0b11][body.length % 4] ?? 0;
	if (BASE64URL.indexOf(body[body.length - 1] ?? "") & spare) return null;

	return jose.base64url.decode(body);
}
