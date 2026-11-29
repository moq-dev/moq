/**
 * React hooks for reading and writing signals from components.
 *
 * @module
 */

import { useCallback, useMemo, useSyncExternalStore } from "react";
import type { Getter, Setter } from "./index";

/** Subscribes a component to a signal and returns its current value. */
export function useValue<T>(signal: Getter<T>): T {
	// React compares snapshots by identity, which misses an in-place `mutate()` and loops on a
	// readable whose `peek()` builds a new object per call. Snapshot a version bumped per
	// delivery instead, and read the value itself at render.
	const store = useMemo(() => {
		let version = 0;
		return {
			rendered: undefined as T | undefined,
			subscribe(callback: () => void) {
				// Catch a write between the render's read and this subscription.
				if (!Object.is(signal.peek(), store.rendered)) version++;
				return signal.subscribe(() => {
					version++;
					callback();
				});
			},
			version: () => version,
		};
	}, [signal]);

	useSyncExternalStore(store.subscribe, store.version, store.version);
	const value = signal.peek();
	store.rendered = value;
	return value;
}

/**
 * Reads and writes a signal as a `[value, setValue]` pair. Unlike `useState`, `setValue` stores
 * what it is given, a function included; call `signal.update` to transform the value.
 */
export function useSignal<T>(signal: Getter<T> & Setter<T>): [T, (value: T) => void] {
	const value = useValue(signal);
	const setter = useCallback((next: T) => signal.set(next), [signal]);
	return [value, setter];
}
