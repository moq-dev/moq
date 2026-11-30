/**
 * The sequences a lite-05/06 subscription carried datagrams under, so its end can declare them and
 * drop the keys between.
 *
 * A datagram's sequence is its timestamp key, sparse beside a stream track's groups, and a
 * subscriber waits out its tail grace for every key below SUBSCRIBE_END it was neither sent nor
 * told was dropped. Mirrors the Rust `DatagramKeys`.
 *
 * @module
 */

/** The most sequences kept; one evicted is dropped by the end as well, a no-op for a subscriber that received it. */
export const MAX_DATAGRAM_KEYS = 1024;

export class DatagramKeys {
	// One past the highest sequence sent.
	#end = 0n;
	// The sequences sent, in ascending order, oldest dropped first past the cap.
	#keys: bigint[] = [];

	/** Note that a datagram went out under `key`. */
	record(key: bigint): void {
		if (key + 1n > this.#end) this.#end = key + 1n;
		let low = 0;
		let high = this.#keys.length;
		while (low < high) {
			const mid = (low + high) >> 1;
			if (this.#keys[mid] < key) low = mid + 1;
			else high = mid;
		}
		if (this.#keys[low] === key) return;
		this.#keys.splice(low, 0, key);
		if (this.#keys.length > MAX_DATAGRAM_KEYS) this.#keys.shift();
	}

	/** How many sequences are held. */
	get size(): number {
		return this.#keys.length;
	}

	/**
	 * SUBSCRIBE_END's exclusive end given the stream track's own, `floor`, and the key spans in
	 * `floor..end` that no datagram took, to drop first. Keys below `floor` are the stream
	 * track's, which may still be in flight, so none is dropped there.
	 */
	settle(floor: bigint): { end: bigint; spans: [bigint, bigint][] } {
		const end = this.#end > floor ? this.#end : floor;
		const spans: [bigint, bigint][] = [];
		let next = floor;
		for (const key of this.#keys) {
			if (key < floor) continue;
			if (key > next) spans.push([next, key]);
			next = key + 1n;
		}
		if (end > next) spans.push([next, end]);
		return { end, spans };
	}
}
