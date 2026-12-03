import { expect, test } from "bun:test";
import { raceAborted } from "./abort.ts";

// A value that never settles and counts the race's listeners on it.
function pending() {
	let listeners = 0;
	const value = {
		peek: () => undefined,
		subscribe: () => {
			listeners++;
			return () => {
				listeners--;
			};
		},
		changed: () => new Promise<never>(() => {}),
		// biome-ignore lint/suspicious/noThenProperty: race listens to a thenable getter by subscribing.
		then: () => new Promise<never>(() => {}),
	};
	return { value, listeners: () => listeners };
}

test("an abort rejects with its decoded reason and drops every listener", async () => {
	const a = pending();
	const b = pending();
	const reset = new AbortController();
	const raced = raceAborted([a.value, b.value], reset.signal, (reason) => new Error(`decoded ${reason}`));
	expect(a.listeners() + b.listeners()).toBe(2);

	reset.abort("reset");
	await expect(raced).rejects.toThrow("decoded reset");
	expect(a.listeners() + b.listeners()).toBe(0);
});
