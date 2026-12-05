import { Identity, Path } from "@moq/net";
import { checkBytes, checkU53, encode, pathInfo } from "./derive.ts";
import type * as Generation from "./generation.ts";
import { makeConsumer, makeProducer } from "./generation-internal.ts";
import { PATH_LEN } from "./limits.ts";
import { type Profile, parse } from "./profile.ts";
import { bind, expand } from "./secret.ts";

interface ConfigType {
	/** The draft profile this credential follows; another profile is another format. */
	profile: Profile;
	/** Opaque bytes both ends agree on as the broadcast's end-to-end identity. */
	context: Uint8Array;
	/** The key identifier and secret that rotate together. */
	key: Credential.Key;
}

/**
 * An immutable broadcast credential. It holds the secret only as a nonextractable
 * `CryptoKey` outside the object, so it never serializes or prints it.
 */
export class Credential {
	/** The draft profile this credential follows. */
	readonly profile: Profile;
	/** Key identifier. */
	readonly kid: number;

	#context: Uint8Array;

	/**
	 * Check the bounds and take the secret.
	 *
	 * Throws {@link Failure} `profile` for a profile this package does not implement, `identity`
	 * if `context` exceeds 65535 bytes or `kid` is not an integer in `0..=2^53-1`, and
	 * `invalid_secret` if the secret is not 32 bytes or not a nonextractable HKDF key with
	 * `deriveBits` usage.
	 */
	constructor(config: Credential.Config) {
		this.profile = parse(config.profile);
		checkBytes(config.context.byteLength);
		const { kid, secret } = config.key;
		checkU53(kid);
		this.#context = config.context.slice();
		this.kid = kid;
		bind(this, this.profile, secret);
	}

	/** Broadcast context bytes, copied so the credential stays immutable. */
	get context(): Uint8Array {
		return this.#context.slice();
	}

	/**
	 * The opaque broadcast path for a semantic broadcast name, the same for every instance;
	 * rejects with {@link Failure} `identity` past 65535 bytes.
	 */
	async path(broadcast: string): Promise<Path.Valid> {
		const material = await expand(this, pathInfo(this.context, this.kid, broadcast), PATH_LEN);
		return Path.from(encode(material));
	}

	/**
	 * A producing generation for the semantic `broadcast` under `instance`, or a fresh random
	 * instance when omitted. Announce its route under the generation's instance.
	 *
	 * A stable instance promises that its group starts and datagram timestamps never go back,
	 * across restarts too, since each names a key and nonce: pass one only where timestamps are a
	 * clock that keeps rising. A cloned process image (a `fork` without `exec`, a restored VM
	 * snapshot) that keeps an instance repeats nonces; it must take a fresh one.
	 *
	 * Throws {@link Failure} `identity` if `broadcast` exceeds 65535 bytes or is ill-formed.
	 */
	produce(broadcast: string, instance?: Identity.Named): Generation.Producer {
		return makeProducer(this, broadcast, instance ?? Identity.random());
	}

	/**
	 * A consuming generation for the semantic `broadcast` under the publisher's `instance`: the
	 * identity of the route the subscriber resolved, or one the application handed over.
	 *
	 * Throws {@link Failure} `identity` if `broadcast` exceeds 65535 bytes, or if `instance` is
	 * one a session minted, which names no publisher.
	 */
	consume(broadcast: string, instance: Identity.Valid): Generation.Consumer {
		return makeConsumer(this, broadcast, instance);
	}
}

/** Types on {@link Credential}: the handle is the class, these are its associated types. */
export namespace Credential {
	/** What the application distributes over its own authenticated channel. */
	export type Config = ConfigType;

	/** A credential key and its rotation identifier. */
	export interface Key {
		/** Selects among the credentials the application retains; rotating the secret is a new kid. */
		kid: number;
		/**
		 * 32 bytes from a cryptographically secure random generator, or a nonextractable HKDF
		 * `CryptoKey` imported from them with `deriveBits` usage. Bytes are copied into a
		 * nonextractable key at construction; the caller may wipe its buffer afterwards.
		 * WebCrypto cannot report a nonextractable key's length, so a caller passing a
		 * `CryptoKey` owns the 32-byte rule: any other length derives different keys and fails
		 * to decrypt against other implementations.
		 */
		secret: Uint8Array | CryptoKey;
	}
}
