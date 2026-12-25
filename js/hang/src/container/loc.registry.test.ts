import { expect, test } from "bun:test";
import { Time } from "@moq/net";
import { decode, encode } from "./loc.ts";

test("LOC property IDs, including the draft-03 timestamp", async () => {
	const { properties } = await Bun.file(new URL("../../../../vectors/protocol/loc.json", import.meta.url)).json();
	const { TIMESCALE, TIMESTAMP, TIMESTAMP_DRAFT03 } = properties;
	const payload = new Uint8Array();
	// Single-byte varints, with a delta from the timescale to the timestamp.
	expect(encode({ timescale: Time.Timescale(5), timestamp: 9, payload })).toEqual(
		new Uint8Array([4, TIMESCALE, 5, TIMESTAMP - TIMESCALE, 9]),
	);
	expect(decode(new Uint8Array([2, TIMESTAMP_DRAFT03, 9])).timestamp).toBe(9);
});
