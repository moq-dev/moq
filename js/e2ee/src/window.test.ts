import { expect, test } from "bun:test";
import { DATAGRAM_WINDOW } from "./limits.ts";
import { DatagramWindow } from "./window.ts";

test("forgets the oldest past the window", () => {
	const window = new DatagramWindow();
	expect(window.isDuplicate(0n)).toBe(false);
	for (let key = 0n; key < BigInt(DATAGRAM_WINDOW); key++) window.mark(key);
	expect(window.isDuplicate(0n)).toBe(true);
	window.mark(BigInt(DATAGRAM_WINDOW));
	expect(window.isDuplicate(0n)).toBe(false);
	expect(window.isDuplicate(1n)).toBe(true);
});

// Microsecond timestamps are far apart, but the window still holds the last 1024 datagrams.
test("counts datagrams, not ticks", () => {
	const window = new DatagramWindow();
	const tick = (index: number) => 1_000_000n + BigInt(index) * 20_000n;
	for (let index = 0; index < DATAGRAM_WINDOW; index++) window.mark(tick(index));
	for (let index = 0; index < DATAGRAM_WINDOW; index++) expect(window.isDuplicate(tick(index))).toBe(true);
	window.mark(tick(DATAGRAM_WINDOW));
	expect(window.isDuplicate(tick(0))).toBe(false);
	expect(window.isDuplicate(tick(1))).toBe(true);
});

test("a late datagram within the window marks, and one older than it is not held", () => {
	const window = new DatagramWindow();
	window.mark(100n);
	expect(window.isDuplicate(90n)).toBe(false);
	window.mark(90n);
	expect(window.isDuplicate(90n)).toBe(true);
	for (let key = 1000n; key < 1000n + BigInt(DATAGRAM_WINDOW); key++) window.mark(key);
	window.mark(5n);
	expect(window.isDuplicate(5n)).toBe(false);
});
