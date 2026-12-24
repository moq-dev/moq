// A publisher that drops many groups inside a waiting reader's range costs a bounded number of
// recovery subscriptions at once, which ask for what it dropped and nothing else.

import { afterEach, expect, spyOn, test } from "bun:test";
import { useManualClock } from "../clock.test-util.ts";
import type { Run } from "../internal.ts";
import { alternating, DropBurst, settle } from "./drop_burst.test-util.ts";
import { MAX_DROPPED } from "./fills.ts";

const manual = useManualClock();
const debug = spyOn(console, "debug").mockImplementation(() => {});
afterEach(() => debug.mockClear());

/** A reader waiting on group 0 of a track that will drop `count` of its groups. */
async function waiting(count: number) {
	const burst = new DropBurst(BigInt(2 * count + 1));
	void burst.reader.recvGroup().catch(() => {});
	await settle();
	return burst;
}

const asked = (burst: DropBurst): Run[] => burst.recoveries.flatMap((recovery) => recovery.runs);

test("drops in one write are recovered a few at a time, once each, and never the groups between", async () => {
	using _clock = manual();
	const count = 100;
	const burst = await waiting(count);
	await burst.drop(alternating(count));
	await settle();
	expect(burst.out).toBe(MAX_DROPPED);
	for (let next = 0; next < burst.recoveries.length; next++) {
		await burst.recoveries[next].drop();
		burst.recoveries[next].finish();
		await settle();
	}
	expect(asked(burst)).toEqual(alternating(count));
	expect(burst.peak).toBe(MAX_DROPPED);
	burst.close();
});

test("drops trickling in wait for a place, while the subscription still delivers the rest", async () => {
	using _clock = manual();
	const count = 20;
	const burst = await waiting(count);
	for (const run of alternating(count)) {
		await burst.drop([run]);
		await settle(1);
	}
	expect(asked(burst)).toEqual(alternating(MAX_DROPPED));
	await burst.deliver(0n);
	await burst.deliver(2n);
	// One landing gives its place to the next.
	await burst.deliver(1n, burst.recoveries[0]);
	burst.recoveries[0].finish();
	await settle();
	expect(asked(burst)).toEqual(alternating(MAX_DROPPED + 1));
	expect(burst.out).toBe(MAX_DROPPED);
	burst.close();
});

test("what waits goes nowhere once the reader leaves", async () => {
	using _clock = manual();
	const burst = await waiting(50);
	await burst.drop(alternating(50));
	await settle();
	burst.reader.close();
	await settle(5);
	expect(burst.out).toBe(0);
	expect(burst.recoveries).toHaveLength(MAX_DROPPED);
	burst.close();
});
