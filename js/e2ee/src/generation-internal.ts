/**
 * Producing and consuming generations: one publisher instance of one semantic broadcast under a
 * credential.
 *
 * The package exports these as types only: {@link Credential.produce} and
 * {@link Credential.consume} are the only way to obtain one.
 *
 * @module
 */
import { Identity, type Datagram as NetDatagram, type Track as NetTrack } from "@moq/net";
import type { Credential } from "./credential.ts";
import * as Datagram from "./datagram.ts";
import { DATAGRAM, type Domain, GROUP, type Name, scope } from "./derive.ts";
import { Failure } from "./failure.ts";
import { Claim, Keys } from "./key.ts";
import { NameKeys } from "./name.ts";
import * as Track from "./track.ts";

/** Bind a publisher's instance to a consuming generation. */
export let makeConsumer: (credential: Credential, broadcast: string, instance: Identity.Valid) => Consumer;

/**
 * The payload keys of `semantic` in `domain` under `generation`. Package-private: a key seals
 * under any nonce, so only the claims of a producing generation may reach one.
 */
export let keysOf: (generation: Consumer, semantic: string, domain: Domain) => Keys;

/** A producing generation under `instance`. */
export let makeProducer: (credential: Credential, broadcast: string, instance: Identity.Named) => Producer;

/**
 * A consume-only generation: one publisher instance of a semantic broadcast, as a subscriber
 * binds it.
 */
export class Consumer {
	/** The credential this generation derives from. */
	readonly credential: Credential;
	/** The semantic broadcast name every name and key binds. */
	readonly broadcast: string;
	/** The publisher instance every name and key binds. */
	readonly instance: Identity.Named;

	#scope: Uint8Array<ArrayBuffer>;
	#names: NameKeys;

	private constructor(credential: Credential, broadcast: string, instance: Identity.Valid) {
		// A session-minted identity names the announcement, not the publisher.
		if (Identity.isMinted(instance)) throw new Failure("identity");
		let named: Identity.Named;
		try {
			named = Identity.parse(instance);
		} catch {
			throw new Failure("identity");
		}
		this.#scope = scope(credential.context, broadcast, named, credential.kid);
		this.credential = credential;
		this.broadcast = broadcast;
		this.instance = named;
		this.#names = new NameKeys(credential, this.#scope);
	}

	static {
		makeConsumer = (credential, broadcast, instance) => new Consumer(credential, broadcast, instance);
		keysOf = (generation, semantic, domain) => generation.#keys(semantic, domain);
	}

	/** The opaque physical track name for a semantic track name; rejects with {@link Failure} `identity` past 65535 bytes. */
	name(semantic: string): Promise<Name> {
		return this.#names.seal(semantic);
	}

	/**
	 * Decrypt a net subscription under the keys of `semantic`, whatever the track's wire name.
	 * Throws {@link Failure} `identity` past 65535 bytes, closing `track`.
	 */
	consume(track: NetTrack.Subscriber, semantic: string): Track.Subscriber {
		return Track.Subscriber.make(track, this.#owned(track, semantic, GROUP));
	}

	/**
	 * Decrypt a net datagram track under the datagram keys of `semantic`, whatever the track's
	 * wire name. Throws {@link Failure} `identity` past 65535 bytes, closing `track`.
	 */
	consumeDatagrams(track: NetDatagram.Consumer, semantic: string): Datagram.Consumer {
		return Datagram.Consumer.make(track, this.#owned(track, semantic, DATAGRAM));
	}

	// The keys for a track this generation took ownership of, closing it if they cannot exist.
	#owned(track: { close(): void }, semantic: string, domain: Domain): Keys {
		try {
			return this.#keys(semantic, domain);
		} catch (err) {
			track.close();
			throw err;
		}
	}

	#keys(semantic: string, domain: Domain): Keys {
		return new Keys(this.credential, this.#scope, semantic, domain);
	}

	/** The bytes every generation-scoped derivation binds. @internal */
	get scope(): Uint8Array<ArrayBuffer> {
		return this.#scope.slice();
	}

	/** Recover the semantic name of a physical name this generation issued. @internal */
	open(name: string): Promise<string> {
		return this.#names.open(name);
	}
}

/**
 * A producing generation. Every producer of a semantic name under it shares that name's
 * group starts, and separately its datagram timestamps, so a re-created track resumes above
 * every identity written before and none repeats a nonce. Every generation a credential
 * produces for the same broadcast and instance shares them while any of them is held.
 */
export class Producer {
	/** The credential this generation derives from. */
	readonly credential: Credential;
	/** The semantic broadcast name every name and key binds. */
	readonly broadcast: string;
	/** The publisher instance every name and key binds: announce the route under it. */
	readonly instance: Identity.Named;

	#consumer: Consumer;
	#claims: Claims;

	private constructor(credential: Credential, broadcast: string, instance: Identity.Named) {
		this.#consumer = makeConsumer(credential, broadcast, instance);
		this.credential = credential;
		this.broadcast = broadcast;
		this.instance = this.#consumer.instance;
		this.#claims = shared(credential, broadcast, this.instance);
	}

	static {
		makeProducer = (credential, broadcast, instance) => new Producer(credential, broadcast, instance);
	}

	/** The opaque physical track name for a semantic track name; rejects with {@link Failure} `identity` past 65535 bytes. */
	name(semantic: string): Promise<Name> {
		return this.#consumer.name(semantic);
	}

	/**
	 * Recover the semantic name of a physical name this generation issued.
	 *
	 * Rejects with {@link Failure} `identity` if `name` does not parse and `authentication` if this
	 * generation did not issue it. Keeps no state either way.
	 *
	 * @internal
	 */
	open(name: string): Promise<string> {
		return this.#consumer.open(name);
	}

	/**
	 * Protect a net track under the keys of `semantic`, whatever its wire name.
	 *
	 * Resolves once the track's info is committed, at once for an accepted track, so every
	 * write is checked against its timescale before an identity is spent. Rejects with
	 * {@link Failure} `identity` past 65535 bytes, or the net error if the track closes before
	 * accepting. A refused track is aborted with the failure, so its subscribers see why.
	 */
	async produce(track: NetTrack.Producer, semantic: string): Promise<Track.Producer> {
		const keys = this.#keys(track, semantic, GROUP);
		const info = await track.info();
		return Track.Producer.make(track, info, keys, claim(this.#claims, this.#claims.groups, semantic));
	}

	/** Protect a net datagram track under the datagram keys of `semantic`, as {@link produce} does. */
	async produceDatagrams(track: NetDatagram.Producer, semantic: string): Promise<Datagram.Producer> {
		const keys = this.#keys(track, semantic, DATAGRAM);
		const info = await track.info();
		return Datagram.Producer.make(track, info, keys, claim(this.#claims, this.#claims.datagrams, semantic));
	}

	/** How many names this generation claimed, across both domains. @internal */
	get claims(): number {
		return this.#claims.groups.size + this.#claims.datagrams.size;
	}

	// A group track's abort is a cutoff, so `close` follows it to give up the name; a datagram
	// track's abort already ends it.
	#keys(track: { abort(error: Error): void; close?: () => void }, semantic: string, domain: Domain): Keys {
		try {
			return keysOf(this.#consumer, semantic, domain);
		} catch (err) {
			// Only a Failure is thrown.
			track.abort(err as Failure);
			track.close?.();
			throw err;
		}
	}
}

/** Each semantic name's next unallocated id per domain. Never released: a released claim could restart a nonce. */
class Claims {
	readonly groups = new Map<string, Claim>();
	readonly datagrams = new Map<string, Claim>();
}

// The claims of every live producing generation, by credential, broadcast, and instance, so two
// generations of one scope never allocate the same ids. Weak: once the last one is collected,
// the next rests on the instance's promise, as after a restart.
const LIVE = new WeakMap<Credential, Map<string, Map<string, WeakRef<Claims>>>>();

function shared(credential: Credential, broadcast: string, instance: Identity.Named): Claims {
	let broadcasts = LIVE.get(credential);
	if (!broadcasts) {
		broadcasts = new Map();
		LIVE.set(credential, broadcasts);
	}
	for (const [name, instances] of broadcasts) {
		for (const [key, ref] of instances) if (!ref.deref()) instances.delete(key);
		if (instances.size === 0) broadcasts.delete(name);
	}
	let instances = broadcasts.get(broadcast);
	if (!instances) {
		instances = new Map();
		broadcasts.set(broadcast, instances);
	}
	let claims = instances.get(instance)?.deref();
	if (!claims) {
		claims = new Claims();
		instances.set(instance, new WeakRef(claims));
	}
	return claims;
}

// A claim keeps its scope's claims alive while any handle holds it, so a generation produced
// again for the scope while a writer can still encrypt resumes above it.
const SCOPE = new WeakMap<Claim, Claims>();

function claim(scope: Claims, claims: Map<string, Claim>, semantic: string): Claim {
	let claim = claims.get(semantic);
	if (!claim) {
		claim = new Claim();
		claims.set(semantic, claim);
		SCOPE.set(claim, scope);
	}
	return claim;
}
