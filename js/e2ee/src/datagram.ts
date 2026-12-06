/**
 * Protected datagram tracks: writers and readers.
 *
 * A datagram track is a `@moq/net` datagram track protected under a semantic name, independent
 * of any stream track of that name. Each datagram is sealed at its timestamp with frame 0, under
 * the key of the run of timestamps that share its high bits.
 *
 * @module
 */
import { type Datagram as NetDatagram, Track as NetTrack, type Time } from "@moq/net";
import { Failure } from "./failure.ts";
import { type Claim, type Key, type Keys, openNonce, sealNonce } from "./key.ts";
import { MAX_DATAGRAM_PAYLOAD } from "./limits.ts";
import { Pump } from "./pump.ts";
import { DatagramWindow } from "./window.ts";

/** A plaintext datagram: what a producer writes and a consumer reads back. */
export interface Datagram {
	/**
	 * The datagram's key: its presentation timestamp, or on a scale-less track
	 * {@link Time.Timestamp.unscaled} at that key.
	 */
	timestamp: Time.Timestamp;
	/** Application bytes. */
	payload: Uint8Array;
}

/**
 * Exclusive producer for one protected datagram track.
 *
 * Its timestamps must rise across every datagram producer of the semantic name under the
 * generation, independent of its stream track, so a re-created name resumes above every
 * timestamp written before; a timestamp already written is refused before encryption.
 */
export class Producer {
	/** The semantic track name. */
	readonly name: string;
	/** The track's name on the wire. */
	readonly physical: string;

	#inner: NetDatagram.Producer;
	#info: NetDatagram.Info;
	#keys: Keys;
	#claim: Claim;
	// The key of the run the last datagram fell in.
	#key?: Key;
	#pump = new Pump();
	#finished = false;
	#aborted?: Error;

	private constructor(inner: NetDatagram.Producer, info: NetDatagram.Info, keys: Keys, claim: Claim) {
		this.#inner = inner;
		this.#info = info;
		this.#keys = keys;
		this.#claim = claim;
		this.name = keys.semantic;
		this.physical = inner.name;
	}

	/** @internal */
	static make(inner: NetDatagram.Producer, info: NetDatagram.Info, keys: Keys, claim: Claim): Producer {
		return new Producer(inner, info, keys, claim);
	}

	/** The highest priority among the datagram track's subscribers. */
	get priority(): NetDatagram.Producer["priority"] {
		return this.#inner.priority;
	}

	/** The datagram track's terminal result. */
	// fallow-ignore-next-line unused-class-member
	get closed(): NetDatagram.Producer["closed"] {
		return this.#inner.closed;
	}

	/**
	 * Encrypt `datagram` at its timestamp, which must be above every timestamp this name's
	 * datagram tracks wrote under the generation, and send it.
	 *
	 * The timestamp's value is the datagram's identity and its nonce. A predictable failure is
	 * refused before encryption; once encrypted, the identity is spent even if the net write
	 * fails. Rejects with {@link Failure} `reuse`, `identity` past `2^53-1`, `oversize`, or a net
	 * error.
	 */
	async write(datagram: Datagram): Promise<void> {
		if (this.#finished || this.#aborted) throw this.#aborted ?? new Error("datagram track is closed");
		// Checked before the identity is spent.
		const at = NetTrack.rescale(this.#info, datagram.timestamp);
		const id = BigInt(at.value);
		const iv = this.#claim.allocate(id, () => sealNonce(id, 0, datagram.payload.byteLength, MAX_DATAGRAM_PAYLOAD));
		const key = this.#keys.keyIn(this.#key, id);
		this.#key = key;
		const owned = datagram.payload.slice();
		return this.#pump.run(async () => {
			if (this.#aborted) throw this.#aborted;
			const payload = await key.encrypt(iv, owned);
			if (this.#aborted) throw this.#aborted;
			this.#inner.write({ timestamp: at, payload });
		});
	}

	/** Finish after every queued write, refusing new writes immediately. */
	finish(): void {
		if (this.#finished || this.#aborted) return;
		this.#finished = true;
		void this.#pump.run(() => {
			if (!this.#aborted) this.#inner.finish();
		});
	}

	/**
	 * Release this producer: a finished track drains its queued writes, otherwise it closes at once,
	 * rejecting them. Idempotent.
	 */
	close(): void {
		if (this.#finished || this.#aborted) return;
		this.#inner.close();
		this.#aborted = this.#inner.closed.peek() ?? new Error("datagram track is closed");
	}
}

/**
 * A decrypting reader of one protected datagram track, live from when it was created.
 *
 * A datagram that fails to open, or repeats a timestamp already opened, is dropped and counted
 * in {@link rejected}; the track continues.
 */
export class Consumer {
	/** The semantic track name. */
	readonly name: string;
	/** The track's name on the wire. */
	readonly physical: string;

	#inner: NetDatagram.Consumer;
	#keys: Keys;
	// The key of the run the last authentic datagram fell in.
	#key?: Key;
	#window = new DatagramWindow();
	#reads: Promise<unknown> = Promise.resolve();
	#rejected = 0;
	#closed = false;

	private constructor(inner: NetDatagram.Consumer, keys: Keys) {
		this.#inner = inner;
		this.#keys = keys;
		this.name = keys.semantic;
		this.physical = inner.name;
	}

	/** @internal */
	static make(inner: NetDatagram.Consumer, keys: Keys): Consumer {
		return new Consumer(inner, keys);
	}

	/** This consumer's subscriber priority. */
	// fallow-ignore-next-line unused-class-member
	get priority(): number {
		return this.#inner.priority;
	}

	/** The datagram track's publisher properties, once its request is answered. */
	info(): Promise<NetDatagram.Info> {
		return this.#inner.info();
	}

	/** Change this consumer's priority, higher first. */
	// fallow-ignore-next-line unused-class-member
	setPriority(priority: number): void {
		this.#inner.setPriority(priority);
	}

	/**
	 * How many datagrams this reader dropped: ones that failed to open (identity, oversize, or
	 * authentication) and duplicates of a timestamp already opened.
	 */
	get rejected(): number {
		return this.#rejected;
	}

	/** The next authentic datagram, or `undefined` once the track finished or this consumer closed. */
	recv(): Promise<Datagram | undefined> {
		const result = this.#reads.then(() => this.#recv());
		this.#reads = result.catch(() => {});
		return result;
	}

	async #recv(): Promise<Datagram | undefined> {
		for (;;) {
			if (this.#closed) return;
			const datagram = await this.#inner.recv();
			if (!datagram || this.#closed) return;
			const id = BigInt(datagram.timestamp.value);
			if (this.#window.isDuplicate(id)) {
				this.#rejected++;
				continue;
			}
			let payload: Uint8Array;
			try {
				const iv = openNonce(id, 0, datagram.payload.byteLength, MAX_DATAGRAM_PAYLOAD);
				const key = this.#keys.keyIn(this.#key, id);
				payload = await key.decrypt(iv, datagram.payload);
				// Kept only once it opens something, so a forgery cannot evict the cached key.
				this.#key = key;
			} catch (err) {
				if (!(err instanceof Failure)) throw err;
				if (this.#closed) return;
				this.#rejected++;
				continue;
			}
			if (this.#closed) return;
			this.#window.mark(id);
			return { timestamp: datagram.timestamp, payload };
		}
	}

	/** Release this consumer's demand and wake its pending reads. */
	close(): void {
		if (this.#closed) return;
		this.#closed = true;
		this.#inner.close();
	}
}
