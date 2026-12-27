// A publisher that drops many groups inside a waiting reader's range costs a bounded number of
// recovery subscriptions at once, which ask for what it dropped and nothing else.

import { afterAll, afterEach, expect, onTestFinished, spyOn, test } from "bun:test";
import * as fc from "fast-check";
import { useManualClock } from "../clock.test-util.ts";
import { hooks, type Run } from "../internal.ts";
import { alternating, DropBurst, type Recovery, settle } from "./drop_burst.test-util.ts";
import { MAX_DROPPED } from "./fills.ts";

const debug = spyOn(console, "debug").mockImplementation(() => {});
afterAll(() => debug.mockRestore());
const active = new Set<DropBurst>();
afterAll(() => debug.mockRestore());
// A test that fails or times out never closes its own.
afterEach(() => {
	for (const burst of active) burst.close();
	active.clear();
	debug.mockClear();
});
const manual = useManualClock();

/** A reader waiting on group 0 of a track that will drop `count` of its groups. */
async function waiting(count: number) {
	const burst = new DropBurst(BigInt(2 * count + 1));
	active.add(burst);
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

test("skips in one write are applied together, on the subscription and on a recovery", async () => {
	using _clock = manual();
	const count = 100;
	const burst = await waiting(count);
	await burst.drop([{ start: 0n, end: 1n }]);
	await settle();
	// Readers wake between two turns, each looking over every run the track records.
	const turns = new Set<number>();
	let turn = 0;
	const apply = hooks.skipTrackGroups;
	const applied = spyOn(hooks, "skipTrackGroups").mockImplementation((...args) => {
		if (!turns.has(turn)) queueMicrotask(() => turn++);
		turns.add(turn);
		return apply(...args);
	});
	try {
		const skipped = alternating(count);
		for (const stream of [burst, burst.recoveries[0]]) {
			turns.clear();
			applied.mockClear();
			await stream.skip(skipped);
			await settle();
			expect(applied).toHaveBeenCalledTimes(count);
			expect(turns.size).toBe(1);
		}
	} finally {
		applied.mockRestore();
		burst.close();
	}
});

interface History {
	groups: bigint;
	/** Where each write of the publisher's answers ends. */
	writes: bigint[];
	/** How many turns each recovery takes to answer, those out at once overlapping. */
	lag: number;
	/** How many groups past the expired ones the publisher still holds. */
	held: bigint;
}

/** Read a whole track whose history expired, in a few recoveries. */
async function drain({ groups, writes, lag, held }: History) {
	const burst = new DropBurst(groups + held + 1n, groups + held - 1n);
	active.add(burst);
	const answered: Promise<void>[] = [];
	const answer = async (recovery: Recovery) => {
		await settle(lag);
		await recovery.expire();
		recovery.finish();
		await settle();
	};
	burst.onRecovery = (recovery) => answered.push(answer(recovery));
	const ordered = burst.reader.ordered();
	const read: bigint[] = [];
	const drained = (async () => {
		for (let group = await ordered.nextGroup(); group; group = await ordered.nextGroup()) {
			read.push(group.start);
			group.close();
		}
	})();
	await settle();
	for (let i = 0n; i < held; i++) await burst.deliver(groups + i);
	const ends = [...writes.filter((end) => end < groups), groups].sort((a, b) => Number(a - b));
	let start = 0n;
	for (const end of ends) {
		await burst.expire(start, end);
		await settle(1);
		start = end;
	}
	// Each may open more, which join these.
	for (const recovery of answered) await recovery;
	await drained;
	expect(read).toEqual(Array.from({ length: Number(held) }, (_, i) => groups + BigInt(i)));
	// A write's first verdicts fill every place, and fill them once more when an answer lands
	// before the rest is joined. Then the rest is asked for together, in two parts where the
	// track's record of the skips between them starts.
	expect(burst.recoveries.length).toBeLessThanOrEqual(ends.length * (2 * MAX_DROPPED + 2));
	// One for what the subscription had already answered goes out beside those waiting for a place.
	expect(burst.peak).toBeLessThanOrEqual(MAX_DROPPED + 1);
	burst.close();
}

// Every other group is a drop, so these are just past the 1024 the track records. What it forgot is
// asked for again whether or not a held group follows it, each by its own path.
for (const history of [
	{ groups: 2060n, writes: [], lag: 0, held: 0n },
	{ groups: 2060n, writes: [], lag: 2, held: 1n },
]) {
	test(`a window of more expired groups than the track records drains in a few recoveries, ${history.held} held`, async () => {
		using _clock = manual();
		await drain(history);
	});
}

test("a window of expired groups drains in a few recoveries", async () => {
	using _clock = manual();
	let ended = false;
	onTestFinished(() => {
		ended = true;
	});
	const history: fc.Arbitrary<History> = fc.record({
		groups: fc.integer({ min: 1, max: 250 }).map(BigInt),
		writes: fc.uniqueArray(fc.integer({ min: 1, max: 249 }).map(BigInt), { maxLength: 3 }),
		lag: fc.integer({ min: 0, max: 3 }),
		held: fc.integer({ min: 0, max: 2 }).map(BigInt),
	});
	await fc.assert(
		fc.asyncProperty(history, async (history) => {
			// Park a timed-out run, whose next case would land in another test.
			if (ended) await new Promise<never>(() => {});
			await drain(history);
		}),
		{ numRuns: 12 },
	);
});
