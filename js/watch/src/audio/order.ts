import { type Duration, type Instant, now } from "@moq/clock";

/** What a buffered {@link Order} holds for: its bounds and each frame's duration, in microseconds. */
export interface Hold<T> {
	bounds: () => { floor: number; maxDelay: number };
	duration: (read: T) => number;
}

/**
 * Puts one subscription's frames in timestamp order for the audio decoder.
 *
 * Chrome's AudioDecoder stamps every output from its first input, so decoding a subscription's head
 * after frames newer than it shifts the rest of the track, and the ring, anchored at the first
 * decoded frame, cannot place the head anyway. A buffered subscription asks for its groups oldest
 * first and the container's ordered read hands them over in start order, but frames from streams
 * still in flight together may land out of order, which a subscriber must tolerate.
 *
 * So a buffered subscription holds its head until it spans the floor, then releases it sorted: the
 * ring could not start playing before holding that much, so the hold costs no startup latency. A
 * head whose span never reaches the floor, such as a publisher repeating one timestamp, is released
 * once it has waited the subscription's live join max, which bounds what it keeps by arrival time.
 * After that, and throughout when not holding, a frame older than one already decoded is not
 * admitted.
 */
export class Order<T extends { frame: { timestamp: Duration } }> {
	// The current bounds in microseconds, and each frame's duration, while the head is still arriving.
	#hold: Hold<T> | undefined;
	// Keep the original hold so a timeline reset can discard the current head and start ordering
	// again without turning a buffered subscription into an unbounded live pass-through.
	readonly #initialHold: Hold<T> | undefined;
	// The head, in arrival order.
	#held: T[] = [];
	// When the head's first frame arrived.
	#arrived?: Instant;
	// The oldest and newest held timestamps, and where the held audio ends.
	#span?: { oldest: number; newest: number; end: number };
	// The newest frame admitted since the decoder was last reset.
	#newest?: number;

	/** Hold the head within the bounds `hold` reports, or pass each frame straight through. */
	constructor(hold: Hold<T> | undefined) {
		this.#hold = hold;
		this.#initialHold = hold;
	}

	/** Accept a frame, returning the frames released for decoding, oldest first. */
	push(read: T): T[] {
		if (!this.#hold) return [read];
		const { floor, maxDelay } = this.#hold.bounds();

		const timestamp = read.frame.timestamp.asMicros();
		this.#arrived ??= now();
		this.#held.push(read);
		const oldest = Math.min(this.#span?.oldest ?? timestamp, timestamp);
		const newest = Math.max(this.#span?.newest ?? timestamp, timestamp);
		// Through the last packet's end, as playback measures what it holds.
		const end = Math.max(this.#span?.end ?? timestamp, timestamp + this.#hold.duration(read));
		this.#span = { oldest, newest, end };

		const waited = now().since(this.#arrived).asMicros();
		if (end - oldest >= floor || waited >= maxDelay) return this.flush();
		return [];
	}

	/** The newest timestamp among the held head and `released`, the frames still to decode, in microseconds. */
	newest(released: T[]): number | undefined {
		let newest = this.#held.length > 0 ? this.#span?.newest : undefined;
		for (const { frame } of released) {
			const timestamp = frame.timestamp.asMicros();
			if (newest === undefined || timestamp > newest) newest = timestamp;
		}
		return newest;
	}

	/** Release the head as it stands, ending the hold: the track ended, or a gap or end cut it short. */
	flush(): T[] {
		this.#hold = undefined;
		const held = this.#held;
		this.#held = [];
		// Stable, so frames sharing a timestamp keep their arrival order.
		return held.sort((a, b) => a.frame.timestamp.cmp(b.frame.timestamp));
	}

	/** Whether a released frame is still in order for the decoder, recording it if so. */
	admit(read: T): boolean {
		const timestamp = read.frame.timestamp.asMicros();
		if (this.#newest !== undefined && timestamp < this.#newest) return false;
		this.#newest = timestamp;
		return true;
	}

	/** Start the order over after the decoder resets, which restarts its output timestamps. */
	reset(dropHeld = false): void {
		if (dropHeld) {
			this.#hold = this.#initialHold;
			this.#held = [];
			this.#arrived = undefined;
			this.#span = undefined;
		}
		this.#newest = undefined;
	}
}
