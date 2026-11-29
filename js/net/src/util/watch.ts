import type { Dispose, Getter } from "@moq/signals";

/**
 * Implements `Getter.watch` over `peek` and `subscribe`: calls `fn` with the current value on a
 * microtask, then on every change. A change notified first takes the place of that first call,
 * and one notified just after it, carrying the value it read, is not repeated.
 */
export function watchVia<T>(source: Pick<Getter<T>, "peek" | "subscribe">, fn: (value: T) => void): Dispose {
	let initial = true;
	// What the first call read, until the flushes already queued by then have run. A batched
	// source notifies a change made before that read in one of them, repeating what it read.
	// Comparing by identity is sound here because these sources never change a value in place:
	// a PROBE estimate is replaced per report, and a give-up or expiry is a fresh Error.
	let read: { value: T } | undefined;
	const dispose = source.subscribe((value) => {
		const first = read;
		read = undefined;
		initial = false;
		if (first && Object.is(first.value, value)) return;
		fn(value);
	});
	queueMicrotask(() => {
		if (!initial) return;
		initial = false;
		const value = source.peek();
		read = { value };
		// Queued before `fn` runs, so a write `fn` makes, even an in-place one, is still delivered.
		queueMicrotask(() => {
			read = undefined;
		});
		fn(value);
	});
	return () => {
		initial = false;
		dispose();
	};
}
