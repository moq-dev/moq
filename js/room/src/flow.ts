import type { Instant } from "@moq/clock";

/** A screen follows membership even when capture outlives the room. @internal */
export function publishScreen(joined: boolean, live: () => boolean): boolean {
	return joined && live();
}

/** Reconcile a participant after an announcement or a local identity change. @internal */
export function reconcile(present: boolean, local: boolean, exists: boolean) {
	if (present && !local) return exists ? "keep" : "create";
	return exists ? "remove" : "keep";
}

/** The camera owns metadata while present, otherwise the screen does. @internal */
export function primary<T>(camera: T | undefined, screen: () => T | undefined): T | undefined {
	return camera ?? screen();
}

/** Number of records to retire from the front of the window. @internal */
export function expired(expires: readonly Instant[], at: Instant): number {
	let count = 0;
	while (count < expires.length && expires[count].le(at)) count++;
	return count;
}

/** A slot has at most two aliases, the bare kind and its .hang spelling. @internal */
export function aliases<T>(current: readonly T[], path: T, present: boolean): T[] {
	if (!present) return current.filter((p) => p !== path);
	return current.includes(path) ? [...current] : [...current, path];
}
