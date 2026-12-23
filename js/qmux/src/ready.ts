/** One stream's single in-flight frame, awaiting its turn on the wire. */
export interface Waiter {
	readonly id: bigint;
	/** Higher is sent first. */
	order: number;
	/** Breaks ties among equal `order`, oldest first. */
	readonly seq: number;
	readonly bytes: Uint8Array;
	/** Called once as `bytes` is taken for a write: the stream's following frame, if it can
	 *  send one now. */
	readonly next?: () => Uint8Array | undefined;
	readonly resolve: () => void;
	readonly reject: (err: Error) => void;
}

interface Entry extends Waiter {
	/** Its position in the heap. */
	index: number;
}

function before(a: Waiter, b: Waiter): boolean {
	return a.order > b.order || (a.order === b.order && a.seq < b.seq);
}

/** The streams with a queued frame, highest `order` first: a binary heap that knows
 *  where each stream sits, so finding the next is O(1) and any change O(log n). */
export class Ready {
	#heap: Entry[] = [];
	#byId = new Map<bigint, Entry>();

	/** Whether stream `id` has a queued frame. */
	has(id: bigint): boolean {
		return this.#byId.has(id);
	}

	/** How many streams have a queued frame. */
	get size(): number {
		return this.#heap.length;
	}

	/** The next frame to send, if any, without removing it. */
	peek(): Waiter | undefined {
		return this.#heap[0];
	}

	/** Queue a stream's frame; the stream must not already have one. */
	push(waiter: Waiter): void {
		const entry = { ...waiter, index: this.#heap.length };
		this.#byId.set(entry.id, entry);
		this.#heap.push(entry);
		this.#up(entry);
	}

	/** Remove and return a stream's frame, if it has one. */
	remove(id: bigint): Waiter | undefined {
		const entry = this.#byId.get(id);
		if (!entry) return undefined;
		this.#byId.delete(id);
		const last = this.#heap.pop() as Entry;
		if (last !== entry) {
			this.#place(last, entry.index);
			this.#up(last);
			this.#down(last);
		}
		return entry;
	}

	/** Change the priority of a stream's frame, if it has one. */
	reorder(id: bigint, order: number): void {
		const entry = this.#byId.get(id);
		if (!entry) return;
		entry.order = order;
		this.#up(entry);
		this.#down(entry);
	}

	/** Remove every frame, rejecting each with `err`. */
	clear(err: Error): void {
		const heap = this.#heap;
		this.#heap = [];
		this.#byId.clear();
		for (const entry of heap) entry.reject(err);
	}

	#place(entry: Entry, index: number): void {
		this.#heap[index] = entry;
		entry.index = index;
	}

	#up(entry: Entry): void {
		while (entry.index > 0) {
			const at = entry.index;
			const parent = this.#heap[(at - 1) >> 1];
			if (!before(entry, parent)) return;
			this.#place(entry, parent.index);
			this.#place(parent, at);
		}
	}

	#down(entry: Entry): void {
		for (;;) {
			const at = entry.index;
			let child = this.#heap[2 * at + 1];
			if (!child) return;
			const right = this.#heap[2 * at + 2];
			if (right && before(right, child)) child = right;
			if (!before(child, entry)) return;
			this.#place(entry, child.index);
			this.#place(child, at);
		}
	}
}
