import type { Dispose, Getter } from "@moq/signals";

/**
 * Read whichever getter `source` currently holds, observing it only while a reader observes the
 * result. A computed would observe it for good, and observing a connection's `probe` asks
 * the relay for PROBE updates.
 */
export function follow<T>(source: Getter<Getter<T>>): Getter<T> {
	const peek = () => source.peek().peek();

	const subscribe = (fn: (value: T) => void): Dispose => {
		let inner = source.peek();
		let stopInner = inner.subscribe(() => fn(peek()));
		const stopSource = source.subscribe(() => {
			const next = source.peek();
			if (next !== inner) {
				const previous = stopInner;
				inner = next;
				stopInner = inner.subscribe(() => fn(peek()));
				previous();
			}
			fn(peek());
		});
		return () => {
			stopSource();
			stopInner();
		};
	};

	function changed(): Promise<T>;
	function changed(fn: (value: T) => void): Dispose;
	function changed(fn?: (value: T) => void): Promise<T> | Dispose {
		if (!fn) return new Promise<T>((resolve) => changed(resolve));
		let active = true;
		let stopSource: Dispose | undefined;
		let stopInner: Dispose | undefined;
		const dispose = () => {
			active = false;
			stopSource?.();
			stopInner?.();
		};
		// One-shot registrations on both getters, so a callback that waits again registers for the
		// next change instead of joining a subscriber set mid-flush. Release only after `fn` runs, so
		// a reactive reader's next registration overlaps this one and its demand never lapses.
		const fire = () => {
			if (!active) return;
			active = false;
			try {
				fn(peek());
			} finally {
				dispose();
			}
		};
		stopSource = source.changed(fire);
		stopInner = source.peek().changed(fire);
		return dispose;
	}

	const watch = (fn: (value: T) => void): Dispose => {
		let initial = true;
		const dispose = subscribe((value) => {
			initial = false;
			fn(value);
		});
		queueMicrotask(() => {
			if (!initial) return;
			initial = false;
			fn(peek());
		});
		return () => {
			initial = false;
			dispose();
		};
	};

	return { peek, subscribe, changed, watch };
}
