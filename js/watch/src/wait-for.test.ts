import { expect, onTestFinished, test } from "bun:test";
import { Manual } from "@moq/clock/test";
import { Signal } from "@moq/signals";
import { waitFor } from "./wait-for.test-util.ts";

test("a mock gets one observation after the turn's queued effects", async () => {
	onTestFinished(new Manual().install().close);
	let calls = 0;
	let ready = false;
	const result = waitFor(() => {
		calls++;
		return ready;
	}, Boolean);
	queueMicrotask(() => {
		ready = true;
	});
	expect(await result).toBe(true);
	expect(calls).toBe(1);

	// A second observation would manufacture success.
	await expect(
		waitFor(
			() => ++calls,
			(n) => n === 3,
		),
	).rejects.toThrow("After draining effects");
	expect(calls).toBe(2);
});

test("a signal wakes its waiter and releases the predicate after success", async () => {
	onTestFinished(new Manual().install().close);
	const source = new Signal(0);
	const seen: number[] = [];
	const result = waitFor(source, (value) => {
		seen.push(value);
		return value > 0;
	});
	source.set(1);
	expect(await result).toBe(1);
	const changed = source.changed();
	source.set(2);
	await changed;
	expect(seen).toEqual([0, 1]);
});
