import { Merged } from "./merge.ts";

/** What `patch` makes of `target`, leaving both as they were. */
export function merge(target: unknown, patch: unknown): unknown {
	const merged = new Merged(structuredClone(target));
	merged.merge(structuredClone(patch));
	return merged.value;
}
