import { expect, spyOn, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import { Signal } from "@moq/signals";
import { follow } from "./follow.ts";

test("follow observes only the current inner getter, and only while observed", async () => {
	const a = new Signal(1);
	const b = new Signal(2);
	const source = new Signal(a);
	const followed = follow(source);
	const aSubscribe = spyOn(a, "subscribe");
	const bSubscribe = spyOn(b, "subscribe");

	expect(followed.peek()).toBe(1);
	expect(aSubscribe).not.toHaveBeenCalled();

	const seen: number[] = [];
	const dispose = followed.subscribe((value) => seen.push(value));
	a.set(3);
	await yieldNow();
	source.set(b);
	await yieldNow();
	// The replaced getter no longer reaches the reader.
	a.set(4);
	b.set(5);
	await yieldNow();
	expect(seen).toEqual([3, 2, 5]);
	const next = followed.changed();
	b.set(6);
	expect(await next).toBe(6);

	dispose();
	b.set(7);
	await yieldNow();
	expect(seen).toEqual([3, 2, 5, 6]);
	expect(aSubscribe).toHaveBeenCalledTimes(1);
	aSubscribe.mockRestore();
	bSubscribe.mockRestore();
});

test("follow reads undefined while the source holds no getter", async () => {
	const inner = new Signal(1);
	const source = new Signal<Signal<number> | undefined>(undefined);
	const followed = follow(source);
	const seen: (number | undefined)[] = [];
	const dispose = followed.subscribe((value) => seen.push(value));

	expect(followed.peek()).toBeUndefined();
	source.set(inner);
	await yieldNow();
	inner.set(2);
	await yieldNow();
	source.set(undefined);
	await yieldNow();
	inner.set(3);
	await yieldNow();
	expect(seen).toEqual([1, 2, undefined]);
	dispose();
});
