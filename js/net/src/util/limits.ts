import type { WebTransportLike } from "../connection/transport.ts";
import { Session, SessionCode } from "../error.ts";
import { MAX_PROVEN_RUNS } from "../proofs.ts";

/**
 * The largest frame a peer may send, as Rust's `MAX_CACHE_BYTES`: a received frame declaring more
 * is `FrameTooLarge` at its header. A received compressed frame's declared inflated size is held
 * to it too, and its slice to what DEFLATE makes of that size (`Encoder.bound`).
 * @internal
 */
export const MAX_FRAME_BYTES = 32 * 1024 * 1024;

/**
 * Bytes in each segment of a frame written in pieces past one segment, as Rust's
 * `frame::SEGMENT`: segment `i` holds the frame's bytes from `i * SEGMENT_BYTES`. A wire
 * frame within one segment is decoded whole; a larger one streams in.
 * @internal
 */
export const SEGMENT_BYTES = 1024 * 1024;

/**
 * How much a peer may make one session hold, as moq-net's `session::Limits`.
 * Subscriptions, FETCHes, and listing PUBLISHes have no cap: each holds a bidi stream, so stream
 * credit bounds them.
 * @internal
 */
export interface Limits {
	/** Broadcasts (moq-lite) or namespaces (moq-transport) the peer may have announced to us. */
	announces: number;
	/**
	 * Bytes of path the claims a moq-lite-07 peer has announced to us may name in all: a claim
	 * may copy most of its path from another, so a few bytes on the wire can name a long path.
	 */
	announceBytes: number;
	/** Tracks the peer's TRACKS listings of its broadcasts may have us hold at once. */
	tracks: number;
	/**
	 * Bytes the newest group of every track received from the peer may hold in all, which idle
	 * expiry never takes: past it the session sheds its own live edges (see `cache.Edges`).
	 */
	liveEdges: number;
	/** Runs the proven tails of a moq-lite-07 session may hold together, past the first of each. */
	provenRuns: number;
}

/** The default limits, matching moq-net's. @internal */
export const LIMITS: Readonly<Limits> = Object.freeze({
	announces: 100_000,
	announceBytes: 16 << 20,
	tracks: 100_000,
	liveEdges: 256 << 20,
	provenRuns: MAX_PROVEN_RUNS,
});

/** AUTH streams a peer may hold open on one session, as moq-net's `MAX_AUTH_STREAMS`. @internal */
export const MAX_AUTH_STREAMS = 32;

/**
 * Discovery streams (a moq-lite ANNOUNCE_REQUEST, a moq-transport SUBSCRIBE_NAMESPACE) a peer may
 * hold open on one session, as moq-net's `MAX_DISCOVERY_STREAMS`.
 * @internal
 */
export const MAX_DISCOVERY_STREAMS = 1024;

/** A session's count of live peer requests, which closes the session past its cap. @internal */
export class Slots {
	#live = 0;
	#max: number;
	#quic?: WebTransportLike;
	#reason: string;

	constructor(max: number, { quic, reason }: { quic?: WebTransportLike; reason: string }) {
		this.#max = max;
		this.#quic = quic;
		this.#reason = reason;
	}

	/** Take `count` slots, or close the session with TOO_MANY_REQUESTS and throw past the cap. */
	acquire(count = 1) {
		if (this.tryAcquire(count)) return;
		const err = new Session(SessionCode.TooManyRequests, { reason: this.#reason });
		this.#quic?.close({ closeCode: err.code, reason: this.#reason });
		throw err;
	}

	/** Take `count` slots, or leave the session alone and return false past the cap. */
	tryAcquire(count = 1): boolean {
		if (this.#live + count > this.#max) return false;
		this.#live += count;
		return true;
	}

	/** How many slots are left to take. */
	available(): number {
		return this.#max - this.#live;
	}

	/** Give back `count` slots. */
	release(count = 1) {
		this.#live -= count;
	}
}

/** A map whose every entry holds one slot, as moq-net charges each live advertisement. @internal */
export class SlotMap<K, V> extends Map<K, V> {
	#slots: Slots;

	constructor(slots: Slots) {
		super();
		this.#slots = slots;
	}

	override set(key: K, value: V): this {
		if (!this.has(key)) this.#slots.acquire();
		return super.set(key, value);
	}

	override delete(key: K): boolean {
		if (!super.delete(key)) return false;
		this.#slots.release();
		return true;
	}

	override clear() {
		this.#slots.release(this.size);
		super.clear();
	}
}
