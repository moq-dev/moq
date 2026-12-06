import { Failure } from "./failure.ts";
import { KEY_LEN, SECRET_LEN } from "./limits.ts";
import type { Profile } from "./profile.ts";

// Each credential's secret as a nonextractable HKDF key, kept off the public object, with its
// profile as the salt.
const secrets = new WeakMap<object, { key: Promise<CryptoKey>; salt: Uint8Array<ArrayBuffer> }>();

/**
 * Take `secret` for `owner` under `profile`: 32 bytes, imported into a nonextractable key, or
 * such a key.
 *
 * Throws {@link Failure} `invalid_secret` for anything else.
 */
export function bind(owner: object, profile: Profile, secret: Uint8Array | CryptoKey): void {
	const key = importSecret(secret);
	// Every derivation awaits this and reports the failure itself.
	key.catch(() => {});
	secrets.set(owner, { key, salt: new TextEncoder().encode(profile) });
}

function importSecret(secret: Uint8Array | CryptoKey): Promise<CryptoKey> {
	if (secret instanceof Uint8Array) {
		if (secret.byteLength !== SECRET_LEN) throw new Failure("invalid_secret");
		const copy = secret.slice();
		return crypto.subtle.importKey("raw", copy, "HKDF", false, ["deriveBits"]).finally(() => copy.fill(0));
	}
	if (
		typeof CryptoKey === "undefined" ||
		!(secret instanceof CryptoKey) ||
		secret.algorithm.name !== "HKDF" ||
		secret.extractable ||
		!secret.usages.includes("deriveBits")
	) {
		throw new Failure("invalid_secret");
	}
	return Promise.resolve(secret);
}

/** HKDF-SHA-256 under `owner`'s secret with its profile as the salt: `length` bytes of output for `info`. */
export async function expand(
	owner: object,
	info: Uint8Array<ArrayBuffer>,
	length = KEY_LEN,
): Promise<Uint8Array<ArrayBuffer>> {
	const secret = secrets.get(owner);
	if (!secret) throw new Failure("invalid_secret");
	const bits = await crypto.subtle.deriveBits(
		{ name: "HKDF", hash: "SHA-256", salt: secret.salt, info },
		await secret.key,
		length * 8,
	);
	return new Uint8Array(bits);
}
