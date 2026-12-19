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

/**
 * One of a slot's announced aliases. `fresh`: announced since the listing lost sync, so its
 * withdrawal is news. `held`: withdrawn while unsynced, as a reconnect retracts everything,
 * and kept until the next initial set confirms or drops it. @internal
 */
export type Alias<T> = { readonly path: T; readonly state: "live" | "fresh" | "held" };

/**
 * Apply an announcement of `path` to a slot's aliases, the first one watched; at most two, the
 * bare kind and its .hang spelling. @internal
 */
export function aliases<T>(current: readonly Alias<T>[], path: T, present: boolean, synced: boolean): Alias<T>[] {
	const found = current.find((a) => a.path === path);
	if (present) {
		if (!found) return [...current, { path, state: synced ? "live" : "fresh" }];
		return current.map((a) => (a === found && a.state === "held" ? { path, state: "live" } : a));
	}
	if (!found) return [...current];
	if (synced || found.state === "fresh") return current.filter((a) => a !== found);
	return current.map((a) => (a === found ? { path, state: "held" } : a));
}

/** Once the listing syncs, drop the held aliases it never confirmed. @internal */
export function confirm<T>(current: readonly Alias<T>[]): Alias<T>[] {
	return current.filter((a) => a.state !== "held").map((a) => ({ path: a.path, state: "live" }));
}
