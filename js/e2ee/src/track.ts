/**
 * Grouped-frame writers and readers for one protected track.
 *
 * @module
 */
import { type Group as NetGroup, Track as NetTrack } from "@moq/net";
import type { Consumer as Generation } from "./generation-internal.ts";
import * as Group from "./group.ts";
import type { Reader, Writer } from "./internal.ts";
import { type Claim, type Keys, sealNonce } from "./key.ts";
import { MAX_GROUPED_PAYLOAD } from "./limits.ts";
import { Pump } from "./pump.ts";
import { Terminal } from "./terminal.ts";

/**
 * Exclusive producer for one protected track.
 *
 * Group starts must rise across every producer of the semantic name under the generation, so a
 * re-created track resumes above every start written before; a start already allocated is
 * refused before encryption. Every group seals under a key of its own. Every write on the track
 * and its groups runs through one serial pump, so net writes land in call order.
 */
export class Producer {
	/** The semantic track name. */
	readonly name: string;
	/** The track's name on the wire. */
	readonly physical: string;

	#inner: NetTrack.Producer;
	#writer: Writer;
	#keys: Keys;
	#finished = false;

	private constructor(inner: NetTrack.Producer, info: NetTrack.Info, keys: Keys, claim: Claim) {
		this.#inner = inner;
		this.name = keys.semantic;
		this.physical = inner.name;
		this.#writer = { pump: new Pump(), track: info, closed: false, claim };
		this.#keys = keys;
	}

	/** @internal */
	static make(inner: NetTrack.Producer, info: NetTrack.Info, keys: Keys, claim: Claim): Producer {
		return new Producer(inner, info, keys, claim);
	}

	/** The track's final outcome, once its declared end is reached or it aborts. */
	get closed(): NetTrack.Producer["closed"] {
		return this.#inner.closed;
	}

	/**
	 * Start a group with its first frame, after every group this track holds, as
	 * {@link NetTrack.Producer.appendGroup} does: the group starts at the frame's timestamp, which
	 * a timed track converts into its timescale, rounding down. The start must be above every start
	 * this name's tracks allocated under the generation.
	 *
	 * Rejects with {@link Failure} `reuse` if its start was already allocated, `identity` if it
	 * exceeds `2^53-1`, `oversize` as for {@link Group.Producer.writeFrame}, or a net error.
	 */
	async appendGroup(frame: Group.Frame): Promise<Group.Producer> {
		this.#writable();
		// Converted and checked before allocating, so a refused start allocates nothing. The group
		// starts at its first frame: a scale-less track's frame names the key it starts.
		const timestamp = NetTrack.rescale(this.#writer.track, frame.timestamp);
		const start = BigInt(timestamp.value);
		const iv = this.#writer.claim.allocate(start, () =>
			sealNonce(start, 0, frame.payload.byteLength, MAX_GROUPED_PAYLOAD),
		);
		const key = this.#keys.key(start);
		const plaintext = frame.payload.slice();
		// Frame 0 is encrypted and the net group appended with it in call order.
		return this.#writer.pump.run(async () => {
			if (this.#writer.aborted) throw this.#writer.aborted;
			const payload = await key.encrypt(iv, plaintext);
			if (this.#writer.aborted) throw this.#writer.aborted;
			const inner = this.#inner.appendGroup({ payload, timestamp });
			return Group.Producer.make(inner, this.#writer, key);
		});
	}

	/**
	 * Declare the end after queued writes. Existing groups may still be written; new groups
	 * are refused. Idempotent.
	 */
	finish(): void {
		if (this.#finished || this.#writer.closed) return;
		this.#finished = true;
		void this.#writer.pump.run(() => {
			if (!this.#writer.aborted) this.#inner.finish();
		});
	}

	/**
	 * Cut the track off after its newest group and release it at once, ending its open groups and
	 * rejecting pending writes. Idempotent.
	 */
	abort(error: Error): void {
		if (this.#writer.closed) return;
		this.#writer.closed = true;
		this.#writer.aborted = error;
		this.#inner.abort(error);
		this.#inner.close();
	}

	/** Release this producer: drain a declared end, or cancel when nothing finished it. Idempotent. */
	close(): void {
		if (this.#writer.closed) return;
		this.#writer.closed = true;
		if (this.#finished) {
			void this.#writer.pump.run(() => this.#inner.close());
		} else {
			this.#inner.close();
			this.#writer.aborted = this.#inner.closed.peek() ?? undefined;
		}
	}

	#writable(): void {
		if (this.#finished || this.#writer.closed) throw this.#writer.aborted ?? new Error("track is closed");
	}
}

/**
 * A protected track a subscriber can subscribe to, under its semantic name, as `@moq/net`'s
 * track consumer is.
 */
export class Consumer {
	/** The semantic track name. */
	readonly name: string;
	/** The track's name on the wire. */
	readonly physical: string;

	#inner: NetTrack.Consumer;
	#generation: Generation;

	private constructor(inner: NetTrack.Consumer, generation: Generation, semantic: string) {
		this.#inner = inner;
		this.#generation = generation;
		this.name = semantic;
		this.physical = inner.name;
	}

	/** @internal */
	static make(inner: NetTrack.Consumer, generation: Generation, semantic: string): Consumer {
		return new Consumer(inner, generation, semantic);
	}

	/** Subscribe, decrypting each group under its own key. */
	subscribe(subscription?: NetTrack.Subscription): Subscriber {
		return this.#generation.consume(this.#inner.subscribe(subscription), this.name);
	}
}

/**
 * A decrypting subscription to one protected track.
 *
 * A grouped frame that fails to open ends the track and rejects pending reads with that
 * {@link Failure}.
 */
export class Subscriber {
	/** The semantic track name. */
	readonly name: string;
	/** The track's name on the wire. */
	readonly physical: string;

	#inner: NetTrack.Subscriber;
	#reader: Reader;

	private constructor(inner: NetTrack.Subscriber, keys: Keys) {
		this.#inner = inner;
		this.name = keys.semantic;
		this.physical = inner.name;
		this.#reader = { pump: new Pump(), keys, terminal: new Terminal(inner) };
	}

	/** @internal */
	static make(inner: NetTrack.Subscriber, keys: Keys): Subscriber {
		return new Subscriber(inner, keys);
	}

	/**
	 * Receive the next protected group in arrival order, or `undefined` once the track ends. Groups
	 * already held come in the subscription's Group Order, newest first unless it asks ascending.
	 *
	 * Rejects with the {@link Failure} a grouped frame failed to open with, or a net error.
	 */
	async recvGroup(): Promise<Group.Consumer | undefined> {
		this.#reader.terminal.check();
		let group: NetGroup.Consumer | undefined;
		try {
			group = await this.#inner.recvGroup();
		} catch (err) {
			this.#reader.terminal.check();
			throw err;
		}
		if (this.#reader.terminal.failed) {
			group?.close();
			throw this.#reader.terminal.failed;
		}
		return group && Group.Consumer.make(group, this.#reader);
	}

	/**
	 * Unsubscribe, releasing track demand. As in `@moq/net`, groups already received end
	 * after the frames they hold. Idempotent.
	 */
	close(): void {
		this.#reader.terminal.unsubscribe();
	}
}
