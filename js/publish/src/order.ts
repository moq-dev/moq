import * as Catalog from "@moq/hang/catalog";

// The least a window lasts before `delay` is reported, in microseconds of the rendition's own media.
// Mirrors `RATE_WINDOW` in `moq_mux::catalog::Estimator`.
const WINDOW = 1_000_000;

// The highest timestamp each rendition of one broadcast has written. A frame written behind media
// another rendition already wrote has to be waited for by a consumer playing both, by however far it
// trails. Measured from timestamps alone, so neither a capture clock nor a stalled encoder reads as
// delay unless the frames really reach the transport out of order.
//
// Every js/publish timestamp is the installed clock in microseconds, so they compare across
// renditions and one order can be shared by a whole broadcast.
export class Order {
	#highs = new Map<Estimator, number>();

	// Record `estimator`'s frame at `timestamp` and return how far it trails another rendition's
	// highest, or undefined when it trails none.
	write(estimator: Estimator, timestamp: number): number | undefined {
		let others: number | undefined;
		for (const [seat, high] of this.#highs) {
			if (seat !== estimator && (others === undefined || high > others)) others = high;
		}
		const high = this.#highs.get(estimator);
		if (high === undefined || timestamp > high) this.#highs.set(estimator, timestamp);
		return others !== undefined && others > timestamp ? others - timestamp : undefined;
	}

	// Forget `estimator`'s frames, so a rendition that stopped no longer holds the others back. It may
	// resume at another offset, so its next window starts afresh.
	leave(estimator: Estimator): void {
		this.#highs.delete(estimator);
		estimator.restart();
	}
}

// One rendition's measured catalog `delay`, in whole milliseconds. Like moq_mux, measure the
// least trail per window. In the browser, discount catch-up after a page stall as well.
//
// Each window measures the least the rendition's frames trailed the other renditions, and the delay
// is the largest of those. A window closes at the first group to start once a second of media has
// passed beyond any catch-up. A constant offset is in every window, so it shows.
// Lateness only some frames have, such as B-frame reorder or an interleave, has a frame that
// trails nothing in every window, so it never does: the receiver measures it, and counting it here
// too would buffer it twice. Since a window has to close first, a rendition that starts on a frame
// trailing by the reorder never reports it, and the delay only ever rises, as the catalog requires.
export class Estimator {
	#delay = 0;
	// The leading media time at the start, this rendition's highest timestamp and its least trail.
	#window?: { open: number; high: number; trail: number };

	// The catalog field measured so far, absent until nonzero.
	get estimate(): { delay?: Catalog.U53 } {
		return { delay: this.#delay ? Catalog.u53(this.#delay) : undefined };
	}

	// Place a frame written at `timestamp` in the broadcast's `order`, `keyframe` when it starts a
	// group. Returns whether the delay rose.
	write(timestamp: number, order: Order, keyframe: boolean): boolean {
		const previous = this.#window?.high;
		const rose = keyframe && this.#close();

		// A frame with no other rendition to trail trails nothing, so a window holding frames from
		// before another rendition joined never reports the trail of the few after it.
		const behind = order.write(this, timestamp) ?? 0;
		if (!this.#window) {
			// Count the frame interval across a group boundary toward the new window.
			this.#window = { open: (previous ?? timestamp) + behind, high: timestamp, trail: behind };
		} else {
			this.#window.trail = Math.min(this.#window.trail, behind);
			this.#window.high = Math.max(this.#window.high, timestamp);
		}
		return rose;
	}

	// Close the open window if it has lasted long enough, at the group boundary before a keyframe.
	// Returns whether the delay rose.
	#close(): boolean {
		if (!this.#window) return false;
		const { open, high, trail } = this.#window;
		// Discount media spent catching up. A page resuming with one rendition already at the
		// live edge can write seconds of another in one burst, with no sustained offset at all.
		if (high + trail - open < WINDOW) return false;

		const delay = Math.ceil(trail / 1000);
		this.#window = undefined;
		if (delay <= this.#delay) return false;

		this.#delay = delay;
		return true;
	}

	// Measure the next window afresh, keeping the delay already measured.
	restart(): void {
		this.#window = undefined;
	}
}
