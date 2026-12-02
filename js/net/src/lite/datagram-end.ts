/**
 * The highest key a lite-05/06 subscription carried a datagram under, so its end can declare it.
 *
 * A datagram's key is its timestamp, in the groups' space and sparse beside a stream track's
 * groups. A released client counts it as a group and rejects an end at or below it, so the end
 * rises above every datagram sent and drops everything above the stream's own end. Mirrors the
 * Rust `DatagramEnd`.
 *
 * @module
 */

export class DatagramEnd {
	// One past the highest key sent.
	#end = 0n;

	/** Note that a datagram went out under `key`. */
	record(key: bigint): void {
		if (key + 1n > this.#end) this.#end = key + 1n;
	}

	/**
	 * SUBSCRIBE_END's exclusive end given the stream track's own, `floor`, and the span `floor..end`
	 * to drop first, which the stream owes nothing in: its groups end at `floor`, so a datagram's
	 * key there is accounted without a stream, and no key waits out the subscriber's tail grace.
	 * A drop over a key a datagram already took is a no-op for the subscriber.
	 */
	settle(floor: bigint): { end: bigint; span?: [bigint, bigint] } {
		const end = this.#end > floor ? this.#end : floor;
		return end > floor ? { end, span: [floor, end] } : { end };
	}
}
