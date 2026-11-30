import { describe, expect, test } from "bun:test";
import { DatagramKeys, MAX_DATAGRAM_KEYS } from "./datagram-keys.ts";

describe("DatagramKeys", () => {
	test("a stream end alone stays the end", () => {
		expect(new DatagramKeys().settle(4n)).toEqual({ end: 4n, spans: [] });
	});

	test("the end covers the highest datagram and drops the keys between, not below the stream's end", () => {
		const keys = new DatagramKeys();
		for (const key of [12n, 2n, 10n]) keys.record(key);
		// Key 2 is below the stream's end: its groups may be in flight, so nothing there drops.
		expect(keys.settle(4n)).toEqual({
			end: 13n,
			spans: [
				[4n, 10n],
				[11n, 12n],
			],
		});
		expect(keys.settle(20n)).toEqual({ end: 20n, spans: [] });
		// A datagram-only name settles from zero.
		expect(keys.settle(0n).spans).toEqual([
			[0n, 2n],
			[3n, 10n],
			[11n, 12n],
		]);
	});

	test("only a bounded history is kept", () => {
		const keys = new DatagramKeys();
		for (let key = 0; key < MAX_DATAGRAM_KEYS + 10; key++) keys.record(BigInt(100 + key));
		expect(keys.size).toBe(MAX_DATAGRAM_KEYS);
		keys.record(105n);
		expect(keys.size).toBe(MAX_DATAGRAM_KEYS);
	});
});
