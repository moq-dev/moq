import { Errors as NetError } from "@moq/net";
import { MAX_FRAME_BYTES } from "../limits.ts";
import { stringify } from "../parse.ts";
import type { Schema } from "../schema.ts";

/** Options for an {@link Encoder}. */
export interface Config<T = unknown> {
	/** Validate each record before publishing and after decoding. */
	schema?: Schema<T>;
}

/**
 * Encodes JSON records into frame payloads.
 *
 * The track-free core of {@link Producer}. Unlike the `Snapshot` encoder there are no group
 * boundaries to report: a log is an unbroken sequence of self-contained records, so every payload is
 * simply the next frame.
 *
 * Payloads must reach the wire in order. A group has no size cap, so the encoder keeps no budget.
 */
export class Encoder<T> {
	#schema?: Config<T>["schema"];

	constructor(config: Config<T> = {}) {
		this.#schema = config.schema;
	}

	/**
	 * Encode one record into the next frame payload.
	 *
	 * Each record stands alone, so a payload that never reaches the wire leaves a gap in the log but
	 * nothing undecodable. A record larger than the whole-frame limit throws `FrameTooLarge`.
	 */
	encode(value: T): Uint8Array {
		const valid = this.#schema ? this.#schema.parse(value) : value;
		const payload = new TextEncoder().encode(stringify(valid));
		if (payload.length > MAX_FRAME_BYTES) throw new NetError.FrameTooLarge();
		return payload;
	}
}
