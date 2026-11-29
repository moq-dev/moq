import type { Dispose, Getter } from "@moq/signals";

/**
 * Implements `Getter.watch` over `peek` and `subscribe`: calls `fn` with the current value on a
 * microtask, then on every change. A change notified first takes the place of that first call.
 */
export function watchVia<T>(source: Pick<Getter<T>, "peek" | "subscribe">, fn: (value: T) => void): Dispose {
	let initial = true;
	const dispose = source.subscribe((value) => {
		initial = false;
		fn(value);
	});
	queueMicrotask(() => {
		if (!initial) return;
		initial = false;
		fn(source.peek());
	});
	return () => {
		initial = false;
		dispose();
	};
}
