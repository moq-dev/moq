import { DATAGRAM_WINDOW } from "./limits.ts";

/**
 * Datagram duplicate suppression: the timestamp values of the last 1024 datagrams opened, by
 * count rather than by tick, since a track's timestamps are sparse at any scale.
 *
 * Only successful opens are marked, so a forged datagram never burns a real one.
 * A value older than every one held is unknown, not a duplicate: an operational gap.
 */
export class DatagramWindow {
	// Ascending, so the oldest is first.
	#opened: bigint[] = [];

	isDuplicate(key: bigint): boolean {
		const at = this.#find(key);
		return this.#opened[at] === key;
	}

	mark(key: bigint): void {
		const at = this.#find(key);
		if (this.#opened[at] === key) return;
		this.#opened.splice(at, 0, key);
		if (this.#opened.length > DATAGRAM_WINDOW) this.#opened.shift();
	}

	// The index of the first value not below `key`.
	#find(key: bigint): number {
		let low = 0;
		let high = this.#opened.length;
		while (low < high) {
			const mid = (low + high) >> 1;
			if (this.#opened[mid] < key) low = mid + 1;
			else high = mid;
		}
		return low;
	}
}
