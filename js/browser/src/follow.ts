import { type Dispose, type Getter, Signal } from "@moq/signals";

// What a missing getter reads as: never changing, so there is nothing to observe.
const ABSENT: Getter<undefined> = new Signal(undefined);

/**
 * Read whichever getter `source` currently holds, observing it only while a reader observes the
 * result, and undefined while it holds none. A computed would observe it for good, and observing a
 * connection's `probe` asks the relay for PROBE updates.
 */
export function follow<T>(source: Getter<Getter<T>>): Getter<T>;
export function follow<T>(source: Getter<Getter<T> | undefined>): Getter<T | undefined>;
export function follow<T>(source: Getter<Getter<T> | undefined>): Getter<T | undefined> {
	type Value = T | undefined;
	const held = (): Getter<Value> => source.peek() ?? ABSENT;
	const peek = () => held().peek();

	const subscribe = (fn: (value: Value) => void): Dispose => {
		let inner = held();
		let stopInner = inner.subscribe(() => fn(peek()));
		const stopSource = source.subscribe(() => {
			const next = held();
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

	function changed(): Promise<Value>;
	function changed(fn: (value: Value) => void): Dispose;
	function changed(fn?: (value: Value) => void): Promise<Value> | Dispose {
		if (!fn) return new Promise<Value>((resolve) => changed(resolve));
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
		stopInner = held().changed(fire);
		return dispose;
	}

	const watch = (fn: (value: Value) => void): Dispose => {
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
