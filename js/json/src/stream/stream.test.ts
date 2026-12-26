import { afterEach, beforeEach, expect, spyOn, test } from "bun:test";
import type { Installed } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Errors as NetError, StreamCode, Time, Track } from "@moq/net";
import * as z from "zod/mini";
import { hooks } from "../../../net/src/internal.ts";
import { key, resetKeys } from "../key.test-util.ts";
import { TAIL_BYTES } from "../limits.ts";
import { Consumer, Producer, Rolled } from "./index.ts";

let installed: Installed;
beforeEach(() => {
	installed = new Manual().install();
});
afterEach(() => {
	installed.close();
});

beforeEach(resetKeys);

type Rec = { n: number };

// Drain every record currently available from a fresh consumer over the (finished) track.
async function drain(track: Track.Subscriber): Promise<number[]> {
	const consumer = new Consumer<Rec>({ track });
	const out: number[] = [];
	for (;;) {
		const record = await consumer.next();
		if (record === undefined) break;
		out.push(record.value.n);
	}
	return out;
}

test("plaintext roundtrip in order", async () => {
	const track = new Track.Producer("test", {});
	const producer = new Producer<Rec>({ track });
	for (let n = 0; n < 5; n++) producer.append({ n }, key());
	producer.finish();

	expect(await drain(track.subscribe())).toEqual([0, 1, 2, 3, 4]);
});

test("compressed roundtrip in order", async () => {
	const track = new Track.Producer("test", { compression: "deflate" });
	const producer = new Producer<Rec>({ track });
	for (let n = 0; n < 20; n++) producer.append({ n }, key());
	producer.finish();

	expect(await drain(track.subscribe())).toEqual(Array.from({ length: 20 }, (_, n) => n));
});

test("a record past the frame cap is refused, leaving the track open", async () => {
	const track = new Track.Producer("test", { compression: "deflate" });
	const producer = new Producer<string>({ track });
	// One byte of JSON past 32 MiB, with its quotes.
	expect(() => producer.append("x".repeat(32 * 1024 * 1024 - 1), key())).toThrow(
		expect.objectContaining({ code: StreamCode.FrameTooLarge }),
	);
	producer.append("small", key());
	producer.finish();

	const consumer = new Consumer<string>({ track: track.subscribe() });
	expect((await consumer.next())?.value).toBe("small");
});

test("the whole log rides one group, never rolled", async () => {
	const track = new Track.Producer("test", { compression: "deflate" });
	const producer = new Producer<Rec>({ track });
	for (let n = 0; n < 50; n++) producer.append({ n }, key());
	producer.finish();

	// A single group holds everything, and the consumer reads it all in order.
	const subscriber = track.subscribe().ordered();
	const group0 = await subscriber.nextGroup();
	expect(group0?.start).toBe(0n);
	const group1 = await subscriber.nextGroup();
	expect(group1).toBeUndefined();
});

test("records with embedded newlines round-trip (JSON escapes the newline)", async () => {
	// Each record is its own frame (one JSON object), and JSON.stringify escapes control characters,
	// so a string value containing a newline round-trips cleanly.
	const track = new Track.Producer("test", { compression: "deflate" });
	const producer = new Producer<{ s: string }>({ track });
	const value = { s: "line1\nline2\ttab" };
	for (let i = 0; i < 4; i++) producer.append(value, key());
	producer.finish();

	const consumer = new Consumer<{ s: string }>({ track: track.subscribe() });
	const out: { s: string }[] = [];
	for (;;) {
		const record = await consumer.next();
		if (record === undefined) break;
		out.push(record.value);
	}
	expect(out).toEqual([value, value, value, value]);
});

test("a second group is reported while the first is still open", async () => {
	// A stream is one group. A publisher that opens a second lost whatever would have completed the
	// first, so the read reports that rather than handing back the remainder as a continuous log.
	// A boundary-only check would never look at the track again while the first group is open, so
	// this parks forever without the eager check. Written by hand because this producer never rolls.
	const track = new Track.Producer("test", { timescale: Time.Timescale.MILLI, maxAge: null });
	const encode = (record: Rec) => new TextEncoder().encode(JSON.stringify(record));

	// Both groups stay open, the way a publisher writing to two at once leaves them.
	const first = track.appendGroup({ payload: encode({ n: 0 }), timestamp: Time.Timestamp.fromMillis(1) });
	const second = track.appendGroup({ payload: encode({ n: 1 }), timestamp: Time.Timestamp.fromMillis(2) });

	// Read history, so the first group is delivered rather than skipped by the default live join
	// once a newer group exists.
	const consumer = new Consumer<Rec>({ track: track.subscribe({ ranges: [{}] }) });
	expect((await consumer.next())?.value).toEqual({ n: 0 });
	await expect(consumer.next()).rejects.toBeInstanceOf(Rolled);

	// Both mirrors are released. The read that lost the race would otherwise stay registered on the
	// first group, keeping this consumer's subscription reachable after the caller drops it.
	expect(first.demand().wanted.peek()).toBe(false);
	expect(second.demand().wanted.peek()).toBe(false);

	// Sticky: a later read must not report the rest of the first group as a whole log.
	first.writeFrame({ payload: encode({ n: 2 }), timestamp: Time.Timestamp.fromMillis(1) });
	await expect(consumer.next()).rejects.toBeInstanceOf(Rolled);
});

for (const compress of [false, true]) {
	test(`a schema that reads again waits its turn (compress=${compress})`, async () => {
		const track = new Track.Producer("test", { compression: compress ? "deflate" : "none" });
		const producer = new Producer<Rec>({ track });
		producer.append({ n: 1 }, key());
		producer.finish();

		let reentrant: Promise<unknown> | undefined;
		const schema = z.pipe(
			z.object({ n: z.number() }),
			z.transform((record) => {
				reentrant ??= consumer.next();
				return record.n + 1;
			}),
		);
		const consumer = new Consumer({ track: track.subscribe(), schema });
		expect((await consumer.next())?.value).toBe(2);
		expect(await reentrant).toBeUndefined();
	});
}

test("a failed track preserves its error", async () => {
	const track = new Track.Producer("test", {});
	const consumer = new Consumer({ track: track.subscribe() });
	const next = consumer.next();
	const failure = new Error("source failed");
	hooks.abortTrack(track, failure);
	await expect(next).rejects.toBe(failure);
});

test("overlapping reads take turns rather than share the first one's group", async () => {
	// Run at once, both calls would await the same in-flight `recvGroup`, and the loser would take
	// the winner's group for a second one and fail a perfectly good log. Rust gets this from `&mut self`.
	const track = new Track.Producer("test", {});
	const producer = new Producer<Rec>({ track });
	const consumer = new Consumer<Rec>({ track: track.subscribe() });
	const first = consumer.next();
	const second = consumer.next();
	const third = consumer.next();

	producer.append({ n: 0 }, key());
	producer.append({ n: 1 }, key());
	producer.finish();
	expect((await first)?.value).toEqual({ n: 0 });
	expect((await second)?.value).toEqual({ n: 1 });
	expect(await third).toBeUndefined();
});

// Counts the reactions `run` attaches to promises still pending once it returns. A promise holds each
// reaction until it settles, so one left per iteration on a promise that outlives the loop is a leak.
// Recorded by hand: Bun's `mock.contexts` misses the engine's own calls from `Promise.race`.
async function pendingReactions(run: () => Promise<void>): Promise<number> {
	const reacted: Promise<unknown>[] = [];
	const then = Promise.prototype.then;
	const spy = spyOn(Promise.prototype, "then").mockImplementation(function (this: Promise<unknown>, ...args) {
		reacted.push(this);
		return then.apply(this, args);
	} as typeof then);
	try {
		await run();
	} finally {
		spy.mockRestore();
	}
	return reacted.filter((promise) => Bun.peek.status(promise) === "pending").length;
}

// A blocked read races the frame against the track's next group, which stays pending for the whole
// log. Racing it per record must not leave a reaction behind on it each time.
test("blocked reads leave nothing behind on the pending group read", async () => {
	const track = new Track.Producer("test", {});
	const producer = new Producer<Rec>({ track });
	const subscriber = track.subscribe();
	const consumer = new Consumer<Rec>({ track: subscriber });

	const reactions = await pendingReactions(async () => {
		for (let n = 0; n < 1000; n++) {
			const reading = consumer.next();
			producer.append({ n }, key());
			expect((await reading)?.value.n).toBe(n);
		}
	});
	expect(reactions).toBeLessThan(10);

	subscriber.close();
	producer.finish();
});

test("a scale-less log opens its group at the first key, and every record carries it", async () => {
	const track = new Track.Producer("test", {});
	const producer = new Producer<number>({ track });
	producer.append(1, Time.Timestamp.unscaled(4n));
	producer.append(2, Time.Timestamp.unscaled(9n));
	producer.finish();

	const consumer = new Consumer<number>({ track: track.subscribe() });
	const at = Time.Timestamp.unscaled(4n);
	expect(await consumer.next()).toEqual({ value: 1, at });
	expect(await consumer.next()).toEqual({ value: 2, at });
	expect(await consumer.next()).toBeUndefined();
});

test("each record reads back with its capture timestamp", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MILLI, compression: "deflate" });
	const producer = new Producer<number>({ track });
	producer.append(1, Time.Timestamp.fromMillis(1_000));
	producer.append(2, Time.Timestamp.fromMillis(2_000));
	producer.finish();

	const consumer = new Consumer<number>({ track: track.subscribe() });
	const records: [number, number | undefined][] = [];
	for await (const { value, at } of consumer) records.push([value, at?.as(Time.Timescale.MILLI)]);
	expect(records).toEqual([
		[1, 1_000],
		[2, 2_000],
	]);
});

for (const compress of [false, true]) {
	test(`a stream has no record ceiling (compress=${compress})`, async () => {
		const track = new Track.Producer("test", { compression: compress ? "deflate" : "none" });
		const producer = new Producer<Rec>({ track });
		for (let n = 0; n < 9000; n++) producer.append({ n }, key());
		producer.finish();
		const records = await drain(track.subscribe());
		expect(records.length).toBe(9000);
		expect(records.at(-1)).toBe(8999);
	});

	test(`a live stream passes several tails and refuses a truncated replay (compress=${compress})`, async () => {
		const track = new Track.Producer("test", { compression: compress ? "deflate" : "none" });
		const producer = new Producer<{ n: number; pad: string }>({ track });
		const fast = new Consumer<{ n: number; pad: string }>({ track: track.subscribe() });
		const slow = new Consumer<Rec>({ track: track.subscribe() });
		// Three records of 3/8 of the live tail overflow it once (9/8 of it) while the fast reader
		// still reads past the eviction; many small records cost far more to deflate for the same result.
		const pad = "x".repeat((TAIL_BYTES * 3) / 8);
		for (let n = 0; n < 3; n++) {
			producer.append({ n, pad }, key());
			expect((await fast.next())?.value.n).toBe(n);
		}
		await expect(slow.next()).rejects.toMatchObject({ code: StreamCode.Evicted });
		const late = new Consumer<Rec>({ track: track.subscribe() });
		await expect(late.next()).rejects.toMatchObject({ code: StreamCode.Evicted });
		producer.finish();
		expect(await fast.next()).toBeUndefined();
	});
}

test("a finished log appends nothing", async () => {
	const track = new Track.Producer("test", {});
	const producer = new Producer<Rec>({ track });
	producer.append({ n: 0 }, key());
	producer.finish();
	expect(() => producer.append({ n: 1 }, key())).toThrow();
	expect(await drain(track.subscribe())).toEqual([0]);
});

// Mirrors the Rust `appending_after_finish_fails_without_aborting`: a stale append is refused
// without turning the completed log into a failed one.
test("appending after finish fails without failing the log", async () => {
	const track = new Track.Producer("test", {});
	const producer = new Producer<Rec>({ track });
	producer.append({ n: 0 }, key());
	producer.finish();

	expect(() => producer.append({ n: 1 }, key())).toThrow("track is closed");
	expect(() => producer.finish()).not.toThrow();
	expect(await drain(track.subscribe())).toEqual([0]);
});

test("closing a producer ends readers short, and a later finish changes nothing", async () => {
	const track = new Track.Producer("test", {});
	const consumer = new Consumer<Rec>({ track: track.subscribe() });
	const producer = new Producer<Rec>({ track });
	producer.append({ n: 0 }, key());
	expect((await consumer.next())?.value).toEqual({ n: 0 });

	producer.close();
	producer.close();
	producer.finish();
	await expect(consumer.next()).rejects.toBeInstanceOf(NetError.Dropped);
});

// Mirrors the Rust `a_rejected_record_does_not_open_a_group`: a record that can't be encoded ends the
// log, releasing the track so a reader waiting for the first record ends, and every later call
// reports the cause.
test("a record that fails to encode ends the log and reports its cause", async () => {
	const track = new Track.Producer("test", {});
	const consumer = new Consumer<unknown>({ track: track.subscribe() });
	const producer = new Producer<unknown>({ track });
	const next = consumer.next();

	expect(() => producer.append({ n: 1n }, key())).toThrow(TypeError);
	await expect(next).rejects.toBeInstanceOf(NetError.Dropped);
	expect(() => producer.append({ n: 2 }, key())).toThrow(TypeError);
	expect(() => producer.finish()).toThrow(TypeError);
});

test("closing a consumer ends a pending read", async () => {
	const track = new Track.Producer("test", {});
	const consumer = new Consumer<Rec>({ track: track.subscribe() });
	const next = consumer.next();
	consumer.close();
	expect(await next).toBeUndefined();
	expect(await consumer.next()).toBeUndefined();
	consumer.close();
});

test("closing a consumer after the track fails still ends a pending read", async () => {
	const track = new Track.Producer("test", {});
	const consumer = new Consumer<Rec>({ track: track.subscribe() });
	const next = consumer.next();
	track.close();
	consumer.close();
	expect(await next).toBeUndefined();
});

test("closing a consumer while a buffered record is in flight ends the read", async () => {
	const track = new Track.Producer("test", {});
	const consumer = new Consumer<Rec>({ track: track.subscribe() });
	const producer = new Producer<Rec>({ track });
	producer.append({ n: 0 }, key());
	producer.append({ n: 1 }, key());
	expect((await consumer.next())?.value).toEqual({ n: 0 });
	const next = consumer.next();
	// Lands after the record is decoded but before the read settles.
	queueMicrotask(() => consumer.close());
	expect(await next).toBeUndefined();
});
