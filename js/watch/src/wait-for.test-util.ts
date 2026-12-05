// biome-ignore lint/style/noRestrictedImports: a stuck test must fail even when its playback clock is frozen
import { clearImmediate, clearTimeout, setImmediate, setTimeout } from "node:timers";
import type { Getter } from "@moq/signals";

/** Wait for a test signal, or sample non-reactive mocks, with a deadline independent of the playback clock. */
export async function waitFor<T>(source: Getter<T> | (() => T), predicate: (value: T) => boolean): Promise<T> {
	const read = typeof source === "function" ? source : () => source.peek();
	if (typeof source !== "function") {
		const initial = read();
		if (predicate(initial)) return initial;
	}

	let unsubscribe: (() => void) | undefined;
	let poll: ReturnType<typeof setTimeout> | undefined;
	let first: ReturnType<typeof setImmediate> | undefined;
	let deadline: ReturnType<typeof setTimeout> | undefined;
	try {
		return await new Promise<T>((resolve, reject) => {
			const check = () => {
				try {
					const value = read();
					if (predicate(value)) resolve(value);
					else if (typeof source === "function") poll = setTimeout(check, 1);
				} catch (error) {
					reject(error);
				}
			};
			const condition = typeof source === "function" ? `${source} to satisfy ${predicate}` : String(predicate);
			deadline = setTimeout(() => reject(new Error(`Timed out waiting for ${condition}`)), 1000);
			if (typeof source === "function") first = setImmediate(check);
			else {
				unsubscribe = source.subscribe(check);
				check();
			}
		});
	} finally {
		unsubscribe?.();
		clearImmediate(first);
		clearTimeout(poll);
		clearTimeout(deadline);
	}
}
