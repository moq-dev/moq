import { Errors as NetError } from "@moq/net";
import { merge } from "../diff.ts";
import { MissingSnapshot } from "../error.ts";
import { parse } from "../parse.ts";
import type { Config } from "./encoder.ts";

const utf8 = new TextEncoder();

/**
 * Reconstructs a JSON value from the snapshot and delta frames of a group.
 *
 * The track-free core of {@link Consumer}, and the mirror of {@link Encoder}. The caller reads
 * frames from wherever it likes and routes each one by its position in the group: the first frame of
 * every group is a {@link snapshot}, the rest are {@link delta}s.
 *
 * Applying and materializing are separate on purpose. Frames must be applied in order (the merge
 * patches are sequential), but a consumer catching up on a backlog only
 * wants the value at the head, so it applies every frame and calls {@link decode} once. A caller
 * that wants a value per frame just calls it every time.
 */
export class Decoder<T> {
	#schema?: Config<T>["schema"];
	#maxSize?: number;
	// The reconstructed value, `undefined` until the first snapshot.
	#current?: unknown;

	constructor(
		config: Pick<Config<T>, "schema"> & {
			/** Maximum bytes in a frame or the compact JSON of the reconstructed value; unset, neither is limited. */
			maxSize?: number;
		} = {},
	) {
		this.#schema = config.schema;
		this.#maxSize = config.maxSize;
	}

	/**
	 * Apply a group's first frame: a full snapshot that replaces the current value.
	 *
	 * Call this at every group boundary, not only the first. A refused snapshot clears the value,
	 * including one past `maxSize`, which throws `FrameTooLarge`.
	 */
	snapshot(payload: Uint8Array): void {
		this.#current = undefined;
		this.#checkFrame(payload);
		this.#current = this.#checkValue(parse(payload));
	}

	/**
	 * Apply one of a group's later frames: an RFC 7396 merge patch against the current value.
	 *
	 * Throws when no snapshot has been applied yet, since a patch has nothing to apply to. A failed
	 * snapshot or delta clears the value, so later deltas fail until the next snapshot.
	 * A patch or a result past `maxSize` throws `FrameTooLarge`.
	 */
	delta(payload: Uint8Array): void {
		const current = this.#current;
		if (current === undefined) throw new MissingSnapshot();
		this.#current = undefined;
		this.#checkFrame(payload);
		this.#current = this.#checkValue(merge(current, parse(payload)));
	}

	// Refuse an oversized frame before spending anything on parsing it.
	#checkFrame(payload: Uint8Array): void {
		if (this.#maxSize !== undefined && payload.byteLength > this.#maxSize) throw new NetError.FrameTooLarge();
	}

	// Refuse a value whose compact JSON is past the budget, so small patches can't grow it without bound.
	#checkValue(value: unknown): unknown {
		if (this.#maxSize !== undefined && utf8.encode(JSON.stringify(value)).byteLength > this.#maxSize) {
			throw new NetError.FrameTooLarge();
		}
		return value;
	}

	/**
	 * A copy of the reconstructed value as raw JSON, or `undefined` before the first snapshot.
	 *
	 * Copied rather than shared: it is the base every later {@link delta} merges into, so a caller
	 * mutating it would change fields no frame ever carried.
	 */
	get value(): unknown {
		return this.#current === undefined ? undefined : structuredClone(this.#current);
	}

	/**
	 * Materialize the reconstructed value, or `undefined` before the first snapshot.
	 *
	 * The result is the caller's own copy, for the same reason as {@link value}. The state is cloned
	 * even with a schema, since a validator may hand back parts of its input by reference.
	 */
	decode(): T | undefined {
		if (this.#current === undefined) return undefined;
		const value = structuredClone(this.#current);
		return this.#schema ? this.#schema.parse(value) : (value as T);
	}
}
