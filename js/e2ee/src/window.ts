import { DATAGRAM_WINDOW } from "./limits.ts";

const WINDOW = BigInt(DATAGRAM_WINDOW);

/**
 * Datagram duplicate suppression: a 1024-bit sliding bitmask below the greatest opened timestamp.
 *
 * Only successful opens are marked, so a forged datagram never burns a real one.
 * Keys below the window are unknown, not duplicates: an operational gap.
 */
export class DatagramWindow {
	#highest?: bigint;
	#bits = new Uint32Array(DATAGRAM_WINDOW / 32);

	isDuplicate(key: bigint): boolean {
		const highest = this.#highest;
		if (highest === undefined) return false;
		return key <= highest && highest - key < WINDOW && this.#bit(key);
	}

	mark(key: bigint): void {
		const highest = this.#highest;
		if (highest === undefined) {
			this.#highest = key;
		} else if (key > highest) {
			// Slide forward, clearing the slots the new sequences will reuse.
			const last = key < highest + WINDOW ? key : highest + WINDOW;
			for (let cleared = highest + 1n; cleared <= last; cleared++) this.#set(cleared, false);
			this.#highest = key;
		} else if (highest - key >= WINDOW) {
			return;
		}
		this.#set(key, true);
	}

	#bit(key: bigint): boolean {
		const slot = Number(key % WINDOW);
		return (this.#bits[slot >>> 5] & (1 << (slot & 31))) !== 0;
	}

	#set(key: bigint, value: boolean): void {
		const slot = Number(key % WINDOW);
		const mask = 1 << (slot & 31);
		if (value) this.#bits[slot >>> 5] |= mask;
		else this.#bits[slot >>> 5] &= ~mask;
	}
}
