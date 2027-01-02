// biome-ignore lint/style/noRestrictedImports: a stuck test must fail even when its playback clock is frozen
import { clearTimeout, setTimeout } from "node:timers";
import { yieldNow } from "@moq/clock";
import type { Getter } from "@moq/signals";

/** Wait for a signal, or check a synchronous mock after draining the current turn's effects. */
export async function waitFor<T>(source: Getter<T> | (() => T), predicate: (value: T) => boolean): Promise<T> {
	if (typeof source === "function") {
		await yieldNow();
		const value = source();
		if (!predicate(value)) throw new Error(`After draining effects, expected ${source} to satisfy ${predicate}`);
		return value;
	}

	const initial = source.peek();
	if (predicate(initial)) return initial;
	let unsubscribe: (() => void) | undefined;
	let deadline: ReturnType<typeof setTimeout> | undefined;
	try {
		return await new Promise<T>((resolve, reject) => {
			deadline = setTimeout(() => reject(new Error(`Timed out waiting for ${predicate}`)), 1000);
			unsubscribe = source.subscribe((value) => {
				try {
					if (predicate(value)) resolve(value);
				} catch (error) {
					reject(error);
				}
			});
		});
	} finally {
		unsubscribe?.();
		clearTimeout(deadline);
	}
}
