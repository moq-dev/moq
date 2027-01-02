import { Credit } from "./credit.ts";

/** A send half's state, from RFC 9000 §3.1.
 *
 * QMux acknowledges whatever reaches the socket, so "Data Recvd" is a FIN on the
 * socket and a RESET_STREAM is received as soon as it is sent. */
type SendState = "ready" | "dataSent" | "dataRecvd" | "resetSent";

/** The send half of a stream: its state, the peer's MAX_STREAM_DATA, and its offset.
 *
 * The one queued frame reserves credit. It counts toward the final size once
 * the scheduler takes it into a socket write that a reset can no longer drop. */
export class SendHalf {
	#state: SendState = "ready";
	#offset = 0n;
	// Aborted by a reset, ending a write parked on either credit.
	#reset = new AbortController();
	/** The peer's MAX_STREAM_DATA for this stream. */
	readonly credit: Credit;

	constructor(max: bigint) {
		this.credit = new Credit(max);
	}

	/** The bytes sent so far, which is where the next frame starts and the final size. */
	get offset(): bigint {
		return this.#offset;
	}

	/** Whether the half is done on the wire: its FIN reached the socket, or it was reset. */
	get terminal(): boolean {
		return this.#state === "dataRecvd" || this.#state === "resetSent";
	}

	/** Reserve up to `desired` bytes, waiting on stream and connection credit.
	 *  Rejects if the half resets, the session closes, or `signal` aborts. */
	async claim(desired: bigint, conn: Credit, signal: AbortSignal): Promise<bigint> {
		const ended = AbortSignal.any([signal, this.#reset.signal]);
		for (;;) {
			// Like kuic, count a connection stall even if stream credit is also exhausted.
			await conn.wait(ended);
			await this.credit.wait(ended);
			ended.throwIfAborted();
			// Another stream may have spent the connection credit while this waited.
			const stream = this.credit.available;
			const shared = conn.available;
			let n = desired < stream ? desired : stream;
			if (shared < n) n = shared;
			if (n === 0n) continue;
			this.credit.tryClaim(n);
			conn.tryClaim(n);
			return n;
		}
	}

	/** The scheduler took the queued frame into the socket write. */
	commit(): void {
		this.#offset = this.credit.used;
	}

	/** Throw the reset's reason once the half is reset, as a write that claimed credit
	 *  just before a STOP_SENDING must, rather than queue a frame after the reset. */
	throwIfReset(): void {
		this.#reset.signal.throwIfAborted();
	}

	/** Queue the FIN, returning the final size. */
	finish(): bigint {
		if (this.#state !== "ready") throw new Error(`cannot finish a send half in ${this.#state}`);
		this.#state = "dataSent";
		return this.#offset;
	}

	/** The FIN reached the socket. */
	finished(): void {
		if (this.#state === "dataSent") this.#state = "dataRecvd";
	}

	/** Reset the half, returning the final size for RESET_STREAM, or undefined if it
	 *  already ended. Writes parked on its credit reject with `reason`. */
	reset(reason: Error, conn: Credit): bigint | undefined {
		if (this.terminal) return undefined;
		this.#state = "resetSent";
		this.#reset.abort(reason);
		conn.refund(this.credit.used - this.#offset);
		return this.#offset;
	}
}
