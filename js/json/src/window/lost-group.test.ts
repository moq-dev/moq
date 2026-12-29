// A window reader whose newest group keeps losing its stream reads it again and carries on from the
// frame it lost, rather than waiting for a publisher that may not open another group. Mirrors
// rs/moq-net-tests/tests/integration/lost_window.rs.

import { expect, spyOn, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import * as Moq from "@moq/net";
import * as z from "zod/mini";
import { useManualClock } from "../../../net/src/clock.test-util.ts";
import { hooks } from "../../../net/src/internal.ts";
import { lossy, type Via } from "../lossy.test-util.ts";
import { Consumer, type Event, Producer } from "./index.ts";

const manual = useManualClock();

type Rec = { n: number; pad?: string };
// A window event and the second its frame was written.
type Seen = [Event<Rec>, number];

// The first record outweighs every op written here, so a join never asks for a new group.
const record = (n: number): Rec => (n === 1 ? { n, pad: "x".repeat(8_000) } : { n });
const at = (second: number) => Moq.Time.Timestamp.fromMillis(second * 1000);

// What an edit yields: a record pushed, then once four are held, the oldest popped.
function edit(n: number): Seen[] {
	const index = n - 1;
	const seen: Seen[] = [
		[n === 1 ? { checkpoint: { index, records: [record(n)] } } : { push: { index, value: record(n) } }, n],
	];
	if (n > 3) seen.push([{ pop: { start: n - 4, end: n - 3 } }, n]);
	return seen;
}

const edits = (n: number) => Array.from({ length: n }, (_, i) => edit(i + 1)).flat();

interface Options {
	via: Via;
	info?: Moq.Track.InfoInit;
	subscription?: Moq.Track.Subscription;
}

// A publisher whose window a reader follows across lossy links.
async function chain({ via, info, subscription }: Options) {
	const clock = manual();
	const asked: (Moq.Track.Subscription | undefined)[] = [];
	const readers: Consumer<Rec>[] = [];
	const run = await lossy(clock, {
		via,
		info,
		open(track) {
			const reader = new Consumer<Rec>({
				track: {
					subscribe(options) {
						asked.push(options);
						return track.subscribe(options);
					},
				},
				subscription,
			});
			readers.push(reader);
			return {
				async next(): Promise<Seen | undefined> {
					const event = await reader.next();
					return event && [event.value, event.at.asMillis() / 1000];
				},
				close: () => reader.close(),
			};
		},
	});
	const producer = new Producer<Rec>({ track: run.track });
	return {
		...run,
		consumer: readers[0] as Consumer<Rec>,
		// What each subscription asked for, first to last.
		asked,
		clock,
		producer,
		// Write edit `n` at `n` seconds.
		edit(n: number) {
			producer.push(record(n), at(n));
			if (n > 3) producer.pop(1, at(n));
		},
	};
}

const history = (start?: bigint): Moq.Track.Subscription => ({ ranges: [{ start }] });

for (const via of ["session", "origin", "relay", "relay upstream"] as const) {
	for (const compression of ["none", "deflate"] as const) {
		test(`a newest group lost over and over is read again: ${via}, ${compression}`, async () => {
			const { clock, close, ...run } = await chain({ via, info: { compression } });
			for (let n = 1; n <= 8; n++) {
				run.edit(n);
				// Its stream carries the edit, but loses it on the way.
				if (n > 2) run.lose();
				await clock.advance(Duration.secs(1));
				expect(run.seen).toEqual(edits(n));
			}
			expect(run.resets()).toBe(6);
			expect(run.track.largest()?.group).toBe(1000n);
			await close();
		});
	}
}

for (const [via, bound] of [
	["session", 9],
	// Three deliveries for the first join and each of eight more.
	["origin", 27],
] as const) {
	test(`a newest group always lost is given up until the next one: ${via}`, async () => {
		const { clock, close, ...run } = await chain({ via });
		run.edit(1);
		await clock.advance(Duration.secs(1));
		for (let i = 0; i < 100; i++) {
			run.lose();
			await clock.advance(Duration.millis(10));
		}
		expect(run.resets()).toBe(bound);
		run.edit(2);
		await clock.advance(Duration.secs(1));
		expect(run.seen).toEqual(edits(1));
		run.producer.cut();
		run.producer.push(record(3), at(3));
		await clock.advance(Duration.secs(1));
		// The next group restates what was missed.
		const missed: Event<Rec> = { checkpoint: { index: 1, records: [record(2), record(3)] } };
		expect(run.seen).toEqual([...edits(1), [missed, 3]]);
		await close();
	});

	test(`a long-lived group is still read again after many losses: ${via}`, async () => {
		const { clock, close, ...run } = await chain({ via });
		for (let n = 1; n <= 150; n++) {
			run.edit(n);
			if (n % 3 !== 0) run.lose();
			await clock.advance(Duration.secs(1));
		}
		expect(run.seen).toEqual(edits(150));
		// Far more than one allowance of joins survives.
		expect(run.resets()).toBeGreaterThan(90);
		expect(run.track.largest()?.group).toBe(1000n);
		await close();
	});
}

for (const [name, subscription] of [
	["delayed", { ranges: [{ start: { live: { min: null, max: Duration.secs(5) } } }] }],
	["oldest", history()],
	["zero", history(0n)],
] satisfies [string, Moq.Track.Subscription][]) {
	test(`a reader with history that joins again never goes back: ${name}`, async () => {
		const { clock, close, ...run } = await chain({ via: "origin", subscription, info: { maxAge: null } });
		for (let n = 1; n <= 12; n++) {
			if (n <= 4) run.producer.cut();
			run.edit(n);
			if (n > 4) run.lose();
			await clock.advance(Duration.secs(1));
			expect(run.seen).toEqual(edits(n));
		}
		// Each later join asks for no history below the group it lost.
		const [first, ...again] = run.asked;
		expect(first).toEqual(subscription);
		expect(again.length).toBeGreaterThan(0);
		for (const asked of again) expect(asked).toEqual(name === "delayed" ? subscription : history(4000n));
		await close();
	});
}

test("a bounded range still reads its last group again, then ends", async () => {
	const { clock, close, ...run } = await chain({
		via: "origin",
		subscription: { ranges: [{ end: 3000n }] },
		info: { maxAge: null },
	});
	for (let n = 1; n <= 6; n++) {
		if (n <= 3) run.producer.cut();
		run.edit(n);
		if (n > 3) run.lose();
		await clock.advance(Duration.secs(1));
		expect(run.seen).toEqual(edits(n));
	}
	expect(run.ended()).toBe(false);
	run.producer.cut();
	run.edit(7);
	await clock.advance(Duration.secs(1));
	expect(run.seen).toEqual(edits(6));
	expect(run.ended()).toBe(true);
	await close();
});

test("an update outlives a loss, and asks for no history again", async () => {
	const { clock, close, ...run } = await chain({ via: "session", subscription: history(), info: { maxAge: null } });
	expect((await run.consumer.info())?.timescale).toBe(Moq.Time.Timescale.MILLI);
	const step = async (n: number) => {
		run.edit(n);
		if (n > 3) run.lose();
		await clock.advance(Duration.secs(1));
		expect(run.seen).toEqual(edits(n));
	};
	// Bounded ranges are the session asking for the group it lost.
	const asked = () =>
		(run.track.subscription.peek()?.ranges ?? [])
			.filter(({ end }) => end === undefined)
			.map(({ start, priority }) => [start, priority]);
	for (let n = 1; n <= 4; n++) {
		if (n <= 3) run.producer.cut();
		await step(n);
	}
	run.consumer.update({ ranges: [{ priority: 9 }] });
	await clock.advance(Duration.ZERO);
	expect(asked()).toEqual([[3000n, 9]]);
	await step(5);
	expect(asked()).toEqual([[3000n, 9]]);
	await close();
	expect(await run.consumer.info()).toBeUndefined();
});

const payload = (value: unknown) => new TextEncoder().encode(JSON.stringify(value));
const unscaled = (key: bigint) => Moq.Time.Timestamp.unscaled(key);

async function settle(): Promise<void> {
	for (let i = 0; i < 10; i++) await yieldNow();
}

// A track that counts how often it is subscribed to.
function counted(track: Moq.Track.Producer, subscribe: Moq.Track.Producer["subscribe"] = (o) => track.subscribe(o)) {
	const counted = {
		joins: 0,
		subscribe(options?: Moq.Track.Subscription) {
			counted.joins++;
			return subscribe(options);
		},
	};
	return counted;
}

test("groups lost before their first frame join the track again", async () => {
	manual();
	const track = new Moq.Track.Producer("state", {});
	hooks.receiveTrack(track);
	const source = counted(track);
	const reader = new Consumer<number>({ track: source, subscription: history() });
	const next = reader.next();
	hooks.dropTrackGroups(track, 0n, 2n, { reason: "drop" });
	await settle();
	expect(source.joins).toBeGreaterThan(1);
	hooks.createGroup(track, { payload: payload({ offset: 0, records: [1] }), timestamp: unscaled(2n) });
	expect((await next)?.value).toEqual({ checkpoint: { index: 0, records: [1] } });
	reader.close();
	track.close();
});

test("a frame that fails to decode, or a record the schema refuses, is never read again", async () => {
	manual();
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const track = new Moq.Track.Producer("state", {});
	const source = counted(track);
	const reader = new Consumer({ track: source, schema: z.number() });
	const group = track.appendGroup({ payload: payload({ offset: 0, records: [1] }), timestamp: unscaled(0n) });
	expect((await reader.next())?.value).toEqual({ checkpoint: { index: 0, records: [1] } });
	const next = reader.next();
	group.writeFrame({ payload: payload({ pop: 9 }), timestamp: unscaled(0n) });
	group.abort();
	await settle();
	expect(warn).toHaveBeenCalledTimes(1);
	warn.mockRestore();
	track.appendGroup({ payload: payload({ offset: 0, records: [1, 2] }), timestamp: unscaled(1n) });
	expect((await next)?.value).toEqual({ push: { index: 1, value: 2 } });

	track.appendGroup({ payload: payload({ offset: 0, records: [1, 2, "three"] }), timestamp: unscaled(2n) });
	await expect(reader.next()).rejects.toThrow();
	await expect(reader.next()).rejects.toThrow();
	expect(source.joins).toBe(1);
	track.close();
});

test("a track that ended is not joined again for a group it lost", async () => {
	manual();
	for (const finish of [true, false]) {
		const track = new Moq.Track.Producer("state", {});
		const source = counted(track);
		const reader = new Consumer<number>({ track: source });
		// Left open, so it ends with the track.
		track.appendGroup({ payload: payload({ offset: 0, records: [1] }), timestamp: unscaled(0n) });
		expect((await reader.next())?.value).toEqual({ checkpoint: { index: 0, records: [1] } });
		if (finish) track.finish();
		track.close();
		const end = reader.next();
		if (finish) expect(await end).toBeUndefined();
		else await expect(end).rejects.toThrow();
		expect(source.joins).toBe(1);
		reader.close();
	}
});

test("a source that cannot be joined again keeps the subscription it has", async () => {
	manual();
	for (const again of ["same", "throws"]) {
		const track = new Moq.Track.Producer("state", {});
		const only = track.subscribe();
		const source = counted(track, () => {
			if (source.joins > 1 && again === "throws") throw new Error("the broadcast closed");
			return only;
		});
		const reader = new Consumer<number>({ track: source });
		const group = track.appendGroup({ payload: payload({ offset: 0, records: [1] }), timestamp: unscaled(0n) });
		expect((await reader.next())?.value).toEqual({ checkpoint: { index: 0, records: [1] } });
		const next = reader.next();
		group.abort();
		await settle();
		expect(source.joins).toBe(2);
		track.appendGroup({ payload: payload({ offset: 0, records: [1, 2] }), timestamp: unscaled(1n) });
		expect((await next)?.value).toEqual({ push: { index: 1, value: 2 } });
		reader.close();
		track.close();
	}
});
