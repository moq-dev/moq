import type { Credential } from "./credential.ts";
import { checkGroup, type Domain, keyIndex, keyInfo, keyPrefix, nonce } from "./derive.ts";
import { Failure } from "./failure.ts";
import { TAG_LEN } from "./limits.ts";
import { expand } from "./secret.ts";

/** The 96-bit nonce of a checked AEAD operation. */
export type Nonce = Uint8Array<ArrayBuffer>;

/**
 * Check an encryption of `length` plaintext bytes at `(group, frame)`, refusing identity, then
 * size, the same order in every core.
 */
export function sealNonce(group: bigint, frame: number, length: number, limit: number): Nonce {
	const iv = nonce(group, frame);
	if (length + TAG_LEN > limit) throw new Failure("oversize");
	return iv;
}

/** Check a decryption of a `length`-byte payload at `(group, frame)`, refusing identity, then size. */
export function openNonce(group: bigint, frame: number, length: number, limit: number): Nonce {
	const iv = nonce(group, frame);
	if (length < TAG_LEN || length > limit) throw new Failure("oversize");
	return iv;
}

/** One AES-128-GCM payload key: a group's, or a run of datagrams'. */
export class Key {
	/** The key's index: a group's start, or a datagram run's high bits. */
	readonly index: bigint;

	#key: Promise<CryptoKey>;

	constructor(index: bigint, key: Promise<CryptoKey>) {
		this.index = index;
		this.#key = key;
		// Every encrypt and decrypt awaits this and reports the failure itself.
		this.#key.catch(() => {});
	}

	/** Encrypt under a checked nonce, returning ciphertext followed by the tag. */
	async encrypt(iv: Nonce, plaintext: Uint8Array<ArrayBuffer>): Promise<Uint8Array<ArrayBuffer>> {
		const key = await this.#key;
		return new Uint8Array(
			await crypto.subtle.encrypt({ name: "AES-GCM", iv, tagLength: TAG_LEN * 8 }, key, plaintext),
		);
	}

	/** Decrypt under a checked nonce; a bad tag is {@link Failure} `authentication`. */
	async decrypt(iv: Nonce, payload: Uint8Array): Promise<Uint8Array<ArrayBuffer>> {
		const key = await this.#key;
		// WebCrypto takes only ArrayBuffer-backed views.
		const data = payload.buffer instanceof ArrayBuffer ? (payload as Uint8Array<ArrayBuffer>) : payload.slice();
		let opened: ArrayBuffer;
		try {
			opened = await crypto.subtle.decrypt({ name: "AES-GCM", iv, tagLength: TAG_LEN * 8 }, key, data);
		} catch {
			throw new Failure("authentication");
		}
		return new Uint8Array(opened);
	}
}

/**
 * One semantic name's payload keys in one domain under a generation: the HKDF info they share,
 * completed by each key's index.
 */
export class Keys {
	/** The semantic name these keys derive from. */
	readonly semantic: string;
	/** The domain these keys protect. */
	readonly domain: Domain;

	#credential: Credential;
	#prefix: Uint8Array<ArrayBuffer>;

	/** Throws {@link Failure} `identity` if `semantic` exceeds 65535 bytes or is ill-formed. */
	constructor(credential: Credential, scope: Uint8Array, semantic: string, domain: Domain) {
		this.#prefix = keyPrefix(scope, semantic, domain);
		this.#credential = credential;
		this.semantic = semantic;
		this.domain = domain;
	}

	/** The key that protects the object at `id`; throws {@link Failure} `identity` past `2^53-1`. */
	key(id: bigint): Key {
		const index = keyIndex(this.domain, id);
		return new Key(index, aesKey(this.bytes(index)));
	}

	/** The key for `id`, reusing `cached` when it already covers it. */
	keyIn(cached: Key | undefined, id: bigint): Key {
		return cached?.index === keyIndex(this.domain, id) ? cached : this.key(id);
	}

	/** The 16 raw bytes of the key at `index`. */
	bytes(index: bigint): Promise<Uint8Array<ArrayBuffer>> {
		return expand(this.#credential, keyInfo(this.#prefix, index));
	}
}

async function aesKey(bytes: Promise<Uint8Array<ArrayBuffer>>): Promise<CryptoKey> {
	const raw = await bytes;
	try {
		return await crypto.subtle.importKey("raw", raw, "AES-GCM", false, ["encrypt", "decrypt"]);
	} finally {
		raw.fill(0);
	}
}

/**
 * The next unallocated group start or datagram timestamp of one semantic name in one domain.
 *
 * Every producer of the name under a generation shares it and it is never released, so no
 * identity repeats a nonce under its key.
 */
export class Claim {
	/** The next unallocated id. */
	next = 0n;

	/**
	 * Allocate `id`, refusing one already allocated with {@link Failure} `reuse` or one past
	 * `2^53-1` with `identity`, committed only if the synchronous `check` passes.
	 */
	allocate<T>(id: bigint, check: () => T): T {
		if (id < this.next) throw new Failure("reuse");
		checkGroup(id);
		const value = check();
		this.next = id + 1n;
		return value;
	}
}
