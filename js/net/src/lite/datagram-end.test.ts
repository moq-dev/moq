import { describe, expect, test } from "bun:test";
import { DatagramEnd } from "./datagram-end.ts";

describe("DatagramEnd", () => {
	test("a stream end alone stays the end", () => {
		expect(new DatagramEnd().settle(4n)).toEqual({ end: 4n });
	});

	test("the end covers the highest datagram and drops everything above the stream's end", () => {
		const sent = new DatagramEnd();
		for (const key of [12n, 2n, 10n]) sent.record(key);
		// Key 2 is below the stream's end: its groups may be in flight, so nothing there drops.
		expect(sent.settle(4n)).toEqual({ end: 13n, span: [4n, 13n] });
		expect(sent.settle(20n)).toEqual({ end: 20n });
		// A datagram-only name settles from zero.
		expect(sent.settle(0n)).toEqual({ end: 13n, span: [0n, 13n] });
	});
});
