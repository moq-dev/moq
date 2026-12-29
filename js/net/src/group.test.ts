import { expect, test } from "bun:test";
import { Duration, now, yieldNow } from "@moq/clock";
import { Signal } from "@moq/signals";
import { useManualClock } from "./clock.test-util.ts";
import { FrameTooLarge, ProtocolViolation, StreamCode, StreamError, TimestampMismatch } from "./error.ts";
import { Encoder } from "./flate/encoder.ts";
import { Producer } from "./group.ts";
import { timestampObjectId } from "./ietf/object.ts";
import { hooks, type Replacement } from "./internal.ts";
import { frameText, textFrame } from "./mock.ts";
import { Timescale, Timestamp } from "./time.ts";
import { authoredInfo, Producer as TrackProducer } from "./track.ts";

const manual = useManualClock();

const dec = new TextDecoder();

test("skip discards unread frames for existing and future mirrors", async () => {
	const producer = new Producer(0n);
	const early = producer.mirror();
	producer.writeFrame(textFrame("buffered", Timestamp.fromMillis(0)));
	expect(hooks.groupCacheBytes(producer)).toBeGreaterThan(0);
	producer.skip();
	for (const reader of [early, producer.mirror()]) {
		await expect(reader.readFrame()).rejects.toMatchObject({ code: StreamCode.Skip });
		reader.close();
	}
	expect(hooks.groupCacheBytes(producer)).toBe(0);
});

test("a transport offset costs no frame storage and proves no group start", async () => {
	const offset = 9000 + 7;
	const producer = new Producer(0n);
	hooks.startGroup(producer, offset);
	const early = producer.mirror();
	expect(hooks.groupStarted(early)).toBe(false);
	expect(hooks.groupTimestamp(early)).toBeUndefined();
	for (let i = 0; i < 9000; i++)
		producer.writeFrame({ payload: new Uint8Array([i % 256]), timestamp: Timestamp.fromMillis(i) });
	const late = producer.mirror();
	for (const reader of [early, late]) {
		expect(hooks.groupStarted(reader)).toBe(true);
		expect(hooks.groupTimestamp(reader)).toBeUndefined();
		for (let i = 0; i < 9000; i++) {
			const frame = await reader.readFrameIndex();
			expect(frame?.index).toBe(offset + i);
			expect(frame?.payload[0]).toBe(i % 256);
		}
		reader.close();
	}
	expect(() => producer.writeFrame(textFrame("more", Timestamp.fromMillis(9000)))).not.toThrow();
});

test("a compressed group cannot start without its dictionary prefix", () => {
	const producer = new Producer(0n);
	hooks.startGroup(producer, 5);
	expect(() => hooks.bindGroupCompression(producer, true)).toThrow("compressed group lacks its prefix");
	producer.finish();
});

// A group's timestamps never decrease, so a frame below its predecessor is refused where it is
// written, whole or streamed; a tie is fine. Mirrors the Rust `a_frame_below_its_predecessor_is_refused`.
test.each([
	[0, [0, 40, 40], undefined],
	[0, [0, 80, 40], 2],
	[10, [15, 12, 20], 1],
] as const)("from %d, frames at %p refuse the one at %p", (start, frames, refused) => {
	const track = authoredInfo({ timescale: Timescale.MILLI });
	for (const streamed of [false, true]) {
		const producer = new Producer(BigInt(start));
		hooks.bindGroupTimed(producer, track);
		frames.forEach((ms, index) => {
			const timestamp = Timestamp.fromMillis(ms);
			const write = () => {
				if (!streamed) return producer.writeFrame({ payload: new Uint8Array([index]), timestamp });
				const frame = producer.createFrame({ size: 1, timestamp });
				frame.write(new Uint8Array([index]));
				frame.finish();
			};
			if (index === refused) expect(write).toThrow(TimestampMismatch);
			else write();
		});
		producer.finish();
	}
});

// moq-timestamp Object IDs come from the held frames in order from frame 0: each is its timestamp's
// offset from the start, or one past the previous ID on a tie. A copy without frame 0 proves none,
// so only its last ID's lower bound is known. Mirrors the Rust `GroupState::timed_ids`.
test("timed Object IDs follow the held frames from frame 0", () => {
	const track = authoredInfo({ timescale: Timescale.MILLI });
	const producer = new Producer(1000n);
	hooks.bindGroupTimed(producer, track);
	for (const ms of [1000, 1033, 1033, 1033, 1100]) producer.writeFrame(textFrame("x", Timestamp.fromMillis(ms)));
	const reader = producer.consume();
	expect([0, 1, 2, 3, 4].map((index) => hooks.groupTimedId(reader, index, Timescale.MILLI))).toEqual([
		0n,
		33n,
		34n,
		35n,
		100n,
	]);
	expect(hooks.groupLastTimedId(producer, Timescale.MILLI)).toBe(100n);
	expect(hooks.groupTimedFrame(producer, 34n, Timescale.MILLI)).toBe(2);
	expect(hooks.groupTimedFrame(producer, 36n, Timescale.MILLI)).toBe(4);
	expect(hooks.groupTimedFrame(producer, 101n, Timescale.MILLI)).toBe(5);
	reader.close();
	producer.finish();

	const resumed = new Producer(1000n);
	hooks.startGroup(resumed, 2);
	hooks.bindGroupTimed(resumed, track);
	resumed.writeFrame(textFrame("x", Timestamp.fromMillis(1033)));
	const tail = resumed.consume();
	expect(hooks.groupTimedId(tail, 2, Timescale.MILLI)).toBeUndefined();
	expect(hooks.groupTimedFrame(resumed, 33n, Timescale.MILLI)).toBeUndefined();
	// The ID of frame 2 at 1033 is at least 33.
	expect(hooks.groupLastTimedId(resumed, Timescale.MILLI)).toBe(33n);
	tail.close();
	resumed.finish();
});

// A join's Largest Object resumes the moq-timestamp derivation from the last frame it reached, and
// always agrees with deriving every ID from frame 0: across ties, skipped ticks, streamed frames,
// queries that skip several writes, and queries below the last one answered. Mirrors the Rust
// `the_last_timed_id_matches_a_fresh_derivation`.
test("the last timed Object ID matches a fresh derivation", () => {
	const start = 1000n;
	const track = authoredInfo({ timescale: Timescale.MILLI });
	const producer = new Producer(start);
	hooks.bindGroupTimed(producer, track);
	const reader = producer.consume();
	const written: bigint[] = [];
	const fresh = (index: number) => {
		let id: bigint | undefined;
		for (const dts of written.slice(0, index + 1)) id = timestampObjectId(start, id, dts).id;
		return id;
	};
	let seed = 0x9e3779b9;
	let time = start;
	for (let step = 0; step < 200; step++) {
		seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
		if (step > 0) time += [0n, 0n, 1n, 33n][seed % 4] ?? 0n;
		written.push(time);
		const timestamp = Timestamp.fromMillis(Number(time));
		if (step % 7 === 3) {
			const frame = producer.createFrame({ size: 1, timestamp });
			frame.write(new Uint8Array([1]));
			frame.finish();
		} else producer.writeFrame({ payload: new Uint8Array([1]), timestamp });
		if (seed % 3 !== 0) expect(hooks.groupLastTimedId(producer, Timescale.MILLI)).toBe(fresh(step));
		if (seed % 5 === 0) {
			const earlier = seed % (step + 1);
			expect(hooks.groupTimedId(reader, earlier, Timescale.MILLI)).toBe(fresh(earlier));
		}
	}
	expect(hooks.groupLastTimedId(producer, Timescale.MILLI)).toBe(fresh(written.length - 1));
	expect(fresh(written.length - 1)).toBeGreaterThan(BigInt(written.length));
	reader.close();
	producer.finish();
});

// A join reads the cached group's moq-timestamp Object ID from the group itself, never replaying it
// into a mirror, and agrees with what a mirror of it derives.
test("a join reads the cached timed Object ID without mirroring the group", () => {
	const producer = new TrackProducer("timed", { timescale: Timescale.MILLI, maxAge: Duration.millis(60_000) });
	const subscriber = producer.subscribe({ ranges: [{}] });
	const group = hooks.createEmpty(producer, 1000n);
	const ids: (bigint | undefined)[] = [];
	for (const [index, ms] of [1000, 1033, 1033, 1100].entries()) {
		group.writeFrame(textFrame("x", Timestamp.fromMillis(ms)));
		const direct = hooks.cachedTimedId(subscriber, 1000n, index, Timescale.MILLI);
		const mirrored = hooks.cachedGroup(subscriber, 1000n);
		if (!mirrored) throw new Error("the group is not cached");
		expect(direct).toBe(hooks.groupTimedId(mirrored, index, Timescale.MILLI));
		mirrored.close();
		ids.push(direct);
	}
	expect(ids).toEqual([0n, 33n, 34n, 100n]);
	group.finish();
	subscriber.close();
	producer.close();
});

test("a frame read late keeps the instant it landed, plain, compressed, or resumed", async () => {
	using clock = manual();
	const plain = new Producer(0n);
	const compressed = new Producer(0n);
	// Frame 0 lands before compression binds, so the restored copy must carry its stamp too.
	compressed.writeFrame(textFrame("a"));
	hooks.bindGroupCompression(compressed, true);
	const first = clock.now();
	plain.writeFrame(textFrame("a"));
	clock.jump(Duration.millis(10));
	const second = clock.now();
	plain.writeFrame(textFrame("b"));
	compressed.writeFrame(textFrame("b"));
	clock.jump(Duration.millis(1000));

	const reader = plain.consume();
	expect(reader.tryReadFrame()?.created).toEqual(first);
	expect((await reader.readFrameIndex())?.created).toEqual(second);
	const stored = compressed.consume();
	expect((await hooks.readGroupFrame(stored, true))?.frame.created).toEqual(first);
	expect((await stored.readFrame())?.created).toEqual(second);

	// A frame written in with a stamp of its own still gets this node's.
	const forwarded = new Producer(0n);
	forwarded.writeFrame({
		payload: new Uint8Array([1]),
		created: first,
		timestamp: Timestamp.unscaled(forwarded.start),
	});
	expect(forwarded.consume().tryReadFrame()?.created).toEqual(clock.now());

	// A resumed read takes the stamp the replacement copy holds, not when it was adopted.
	const failing = new Producer(0n);
	const resumed = failing.mirror();
	const replacement = new Producer(0n);
	replacement.writeFrame(textFrame("a"));
	const landed = clock.now();
	replacement.writeFrame(textFrame("b"));
	hooks.recoverGroup(resumed, {
		changed: new Signal(0),
		wants: (cause) => cause.kind === "failed",
		replace: async () => ({
			group: replacement.mirror(),
			expiry: { expired: () => false, changed: [] },
			adopt: () => {},
			discard: () => {},
		}),
	});
	failing.writeFrame(textFrame("a"));
	await resumed.readFrame();
	clock.jump(Duration.millis(1000));
	hooks.abortGroup(failing, new Error("copy failed"));
	expect((await resumed.readFrame())?.created).toEqual(landed);

	for (const producer of [plain, compressed, forwarded, replacement]) producer.finish();
});

test("a group read late keeps the instant it joined, alone, on a track, or resumed", async () => {
	using clock = manual();
	const created = clock.now();
	const alone = new Producer(0n);
	const track = new TrackProducer("test", { timescale: Timescale.MILLI });
	const subscriber = track.subscribe();
	const live = hooks.createEmpty(track, 0n);
	live.writeFrame(textFrame("a"));
	clock.jump(Duration.millis(1000));

	expect(alone.consume().created).toEqual(created);
	expect((await subscriber.recvGroup())?.created).toEqual(created);

	// A resumed read keeps the original group's arrival, not the replacement copy's.
	const original = clock.now();
	const failing = new Producer(0n);
	const resumed = failing.mirror();
	clock.jump(Duration.millis(1000));
	const replacement = new Producer(0n);
	replacement.writeFrame(textFrame("a"));
	replacement.writeFrame(textFrame("b"));
	hooks.recoverGroup(resumed, {
		changed: new Signal(0),
		wants: (cause) => cause.kind === "failed",
		replace: async () => ({
			group: replacement.mirror(),
			expiry: { expired: () => false, changed: [] },
			adopt: () => {},
			discard: () => {},
		}),
	});
	failing.writeFrame(textFrame("a"));
	await resumed.readFrame();
	hooks.abortGroup(failing, new Error("copy failed"));
	expect((await resumed.readFrame())?.payload).toEqual(textFrame("b").payload);
	expect(resumed.created).toEqual(original);

	for (const producer of [alone, live, replacement]) producer.finish();
	subscriber.close();
	track.close();
});

test("zero group PTS keeps its scale and scale-less groups stay unstamped", () => {
	using _clock = manual();
	for (const timestamp of [Timestamp.unscaled(0n), Timestamp.fromMicros(0)]) {
		const producer = new Producer(0n);
		const consumer = producer.consume();
		expect(hooks.groupLatest(consumer)).toBeUndefined();
		producer.writeFrame({ payload: new Uint8Array(), timestamp });
		// A group key is no presentation time.
		expect(hooks.groupLatest(consumer)).toBe(timestamp.scale === undefined ? undefined : timestamp);
		consumer.close();
		producer.finish();
	}
});

test("wanted reflects mirror demand until the last reader leaves", async () => {
	const producer = new Producer(0n);

	// No mirror readers: no demand.
	expect(producer.demand().wanted.peek()).toBe(false);

	const a = producer.mirror();
	const b = producer.mirror();
	expect(producer.demand().wanted.peek()).toBe(true);

	// Closing one of two keeps demand.
	a.close();
	expect(producer.demand().wanted.peek()).toBe(true);

	// Closing the last reader drops demand. Fetch coalescing watches this to cancel a download
	// that everyone has abandoned (a group may never end on its own).
	b.close();
	const wanted = producer.demand().wanted;
	while (wanted.peek()) await wanted.changed();
	expect(wanted.peek()).toBe(false);
});

function pair(key: bigint) {
	const producer = new Producer(key);
	return { producer, consumer: producer.consume() };
}

test("closing a consumer releases only that handle", async () => {
	const { producer, consumer } = pair(0n);
	const other = producer.consume();
	producer.writeFrame({ payload: new Uint8Array([1]), timestamp: Timestamp.fromInstant(now()) });

	consumer.close();
	expect(await consumer.closed).toBeNull();
	expect(producer.closed.peek()).toBeUndefined();

	// The group stays writable, and another reader sees every frame and the end.
	producer.writeFrame({ payload: new Uint8Array([2]), timestamp: Timestamp.fromInstant(now()) });
	producer.finish();
	expect((await other.readFrame())?.payload[0]).toBe(1);
	expect((await other.readFrame())?.payload[0]).toBe(2);
	expect(await other.readFrame()).toBeUndefined();
});

test("closing a consumer ends its own parked reads", async () => {
	const { producer, consumer } = pair(0n);
	const other = producer.consume();
	const reading = consumer.readFrame();
	const waiting = consumer.readable();
	consumer.close();
	expect(await reading).toBeUndefined();
	await waiting;
	expect(consumer.closed.peek()).toBeNull();
	expect(consumer.done).toBe(true);

	// The other reader is still parked on the open group, and reads the next frame.
	const next = other.readFrame();
	producer.writeFrame({ payload: new Uint8Array([1]), timestamp: Timestamp.fromInstant(now()) });
	expect((await next)?.payload[0]).toBe(1);
	expect(other.closed.peek()).toBeUndefined();

	// A later write never reaches the released handle, so it takes nothing from the other reader.
	producer.writeFrame({ payload: new Uint8Array([2]), timestamp: Timestamp.fromInstant(now()) });
	expect(consumer.done).toBe(true);
	expect(consumer.tryReadFrame()).toBeUndefined();
	expect(await consumer.readFrame()).toBeUndefined();
	expect((await other.readFrame())?.payload[0]).toBe(2);
	producer.finish();
});

test("a released consumer ignores a later abort", async () => {
	const { producer, consumer } = pair(0n);
	const reading = consumer.readFrame();
	consumer.close();
	hooks.abortGroup(producer, new Error("upstream"));
	expect(await reading).toBeUndefined();
	expect(await consumer.readFrame()).toBeUndefined();
	expect(await consumer.closed).toBeNull();
});

test("a live group retains its tail, while fast readers keep up and lagging readers fail", async () => {
	const producer = new Producer(0n);
	const fast = producer.consume();
	const slow = producer.consume();
	const payload = new Uint8Array(1024 * 1024);
	for (let key = 0; key < 128; key++) {
		producer.writeFrame({ payload, timestamp: Timestamp.unscaled(producer.start) });
		const frame = await fast.readFrameIndex();
		expect(frame?.index).toBe(key);
		expect(frame?.payload).toBe(payload);
		expect(hooks.groupCacheBytes(producer)).toBeLessThanOrEqual(32 * 1024 * 1024);
	}
	expect(slow.closed.peek()).toMatchObject({ code: StreamCode.Evicted });
	await expect(slow.readFrame()).rejects.toMatchObject({ code: StreamCode.Evicted });
	await expect(producer.consume().readFrame()).rejects.toMatchObject({ code: StreamCode.Evicted });
	expect(producer.closed.peek()).toBeUndefined();
	producer.finish();
	expect(await fast.readFrame()).toBeUndefined();
});

test("empty frames consume tail storage without a frame count ceiling", async () => {
	const producer = new Producer(0n);
	const slow = producer.consume();
	const payload = new Uint8Array();
	for (let index = 0; index < 600_000; index++)
		producer.writeFrame({ payload, timestamp: Timestamp.unscaled(producer.start) });
	expect(hooks.groupFrameCount(producer)).toBe(600_000);
	expect(hooks.groupCacheBytes(producer)).toBeLessThanOrEqual(32 * 1024 * 1024);
	await expect(slow.readFrame()).rejects.toMatchObject({ code: StreamCode.Evicted });
	producer.finish();
});

test("a closed group rejects a further write without discarding committed frames", async () => {
	const { producer, consumer } = pair(0n);
	for (let i = 0; i < 9000; i++) {
		producer.writeFrame({ payload: new Uint8Array([i & 0xff]), timestamp: Timestamp.fromInstant(now()) });
	}
	producer.finish();

	expect(() =>
		producer.writeFrame({ payload: new Uint8Array([0]), timestamp: Timestamp.fromInstant(now()) }),
	).toThrow("group is closed");
	expect(producer.closed.peek()).toBeNull();
	expect((await consumer.readFrame())?.payload[0]).toBe(0);
});

test("an abort after finish keeps the clean outcome", async () => {
	const { producer, consumer } = pair(0n);
	producer.writeFrame({ payload: new Uint8Array([1]), timestamp: Timestamp.fromInstant(now()) });
	producer.finish();
	hooks.abortGroup(producer, new Error("boom"));

	expect(producer.closed.peek()).toBeNull();
	expect((await consumer.readFrame())?.payload[0]).toBe(1);
	expect(await consumer.readFrame()).toBeUndefined();
});

test("a read that starts later skips frames below it instead of returning them", async () => {
	const { producer, consumer } = pair(0n);

	for (let i = 0; i < 10; i++) {
		producer.writeFrame({ payload: new Uint8Array([i]), timestamp: Timestamp.fromInstant(now()) });
	}

	expect(await consumer.readFrameIndex({ from: 5 })).toMatchObject({
		index: 5,
		payload: new Uint8Array([5]),
	});
	expect(await consumer.readFrameIndex({ from: 5 })).toMatchObject({ index: 6 });
});

test("a group with no eviction reads every frame without error", async () => {
	const { producer, consumer } = pair(0n);
	producer.writeFrame({ payload: new Uint8Array([1]), timestamp: Timestamp.fromInstant(now()) });
	producer.writeFrame({ payload: new Uint8Array([2]), timestamp: Timestamp.fromInstant(now()) });
	producer.finish();

	expect((await consumer.readFrame())?.payload[0]).toBe(1);
	expect((await consumer.readFrame())?.payload[0]).toBe(2);
	expect(await consumer.readFrame()).toBeUndefined();
});

test("tryReadFrame drains buffered frames then returns undefined", () => {
	const { producer, consumer } = pair(0n);
	producer.writeFrame(textFrame("a"));
	producer.writeFrame(textFrame("b"));

	expect(dec.decode(consumer.tryReadFrame()?.payload)).toBe("a");
	expect(dec.decode(consumer.tryReadFrame()?.payload)).toBe("b");
	// Nothing buffered: undefined, and the group is not closed so this is not end-of-group.
	expect(consumer.tryReadFrame()).toBeUndefined();
});

test("tryReadFrameIndex reports per-frame indexes", () => {
	const { producer, consumer } = pair(7n);
	producer.writeFrame(textFrame("a"));
	producer.writeFrame(textFrame("b"));

	expect(consumer.tryReadFrameIndex()).toMatchObject({ index: 0, payload: new TextEncoder().encode("a") });
	expect(consumer.tryReadFrameIndex()).toMatchObject({ index: 1, payload: new TextEncoder().encode("b") });
	expect(consumer.tryReadFrameIndex()).toBeUndefined();
});

test("readFrameIndex reports per-frame indexes", async () => {
	const { producer, consumer } = pair(7n);
	producer.writeFrame(textFrame("a"));
	producer.writeFrame(textFrame("b"));

	expect(await consumer.readFrameIndex()).toMatchObject({ index: 0, payload: new TextEncoder().encode("a") });
	expect(await consumer.readFrameIndex()).toMatchObject({ index: 1, payload: new TextEncoder().encode("b") });
});

test("done distinguishes a finished group from one that is merely empty", () => {
	const { producer, consumer } = pair(0n);
	// Open and empty: not done (more frames may arrive), and tryReadFrame is undefined.
	expect(consumer.tryReadFrame()).toBeUndefined();
	expect(consumer.done).toBe(false);

	producer.writeFrame(textFrame("a"));
	// Buffered but closed: still not done until the frame is drained.
	producer.finish();
	expect(consumer.done).toBe(false);

	consumer.tryReadFrame();
	// Drained and closed: now done.
	expect(consumer.tryReadFrame()).toBeUndefined();
	expect(consumer.done).toBe(true);
});

test("a previously obtained closed handle peeks source closure synchronously", () => {
	const { producer, consumer } = pair(0n);
	const closed = consumer.closed;

	producer.finish();

	expect(closed.peek()).toBeNull();
});

test("readable resolves once a frame is buffered", async () => {
	const { producer, consumer } = pair(0n);
	// No frame yet: readable() must stay pending for an empty, open group.
	const readable = consumer.readable();
	let settled = false;
	void readable.then(() => {
		settled = true;
	});
	await Promise.resolve();
	expect(settled).toBe(false);

	// Writing makes it resolve.
	producer.writeFrame(textFrame("hi"));
	await readable; // must not hang
	expect(dec.decode(consumer.tryReadFrame()?.payload)).toBe("hi");
});

test("readable resolves once the group closes, even with nothing buffered", async () => {
	const { producer, consumer } = pair(0n);
	const readable = consumer.readable();
	producer.finish();
	await readable; // resolves on close so callers don't wait forever
	expect(consumer.tryReadFrame()).toBeUndefined();
});

test("readable waits past replayed frames after adopting an open replacement", async () => {
	const producer = new Producer(0n);
	const consumer = producer.mirror();
	const replacement = new Producer(0n);
	const route = new Signal(false);
	const adopted = Promise.withResolvers<void>();
	hooks.recoverGroup(consumer, {
		changed: route,
		wants: () => route.peek(),
		replace: async (index) => {
			expect(index).toBe(1);
			return {
				group: replacement.mirror(),
				expiry: { expired: () => false, changed: [] },
				adopt: () => {
					route.set(false);
					adopted.resolve();
				},
				discard: () => {},
			};
		},
	});
	producer.writeFrame(textFrame("zero"));
	expect(await consumer.readFrame().then(frameText)).toBe("zero");
	replacement.writeFrame(textFrame("zero"));
	route.set(true);

	let settled = false;
	const readable = consumer.readable().then(() => {
		settled = true;
	});
	await adopted.promise;
	// Drain the adoption's microtasks without advancing wall-clock time.
	await new Promise<void>((resolve) => setImmediate(resolve));
	expect(settled).toBe(false);

	replacement.writeFrame(textFrame("one"));
	await readable;
	expect(consumer.tryReadFrameIndex()).toMatchObject({ index: 1, payload: textFrame("one").payload });
	consumer.close();
	producer.finish();
	replacement.finish();
});

test("done ignores replayed frames an adopted copy buffers", async () => {
	const producer = new Producer(0n);
	const consumer = producer.mirror();
	const replacement = new Producer(0n);
	const route = new Signal(false);
	const adopted = Promise.withResolvers<void>();
	hooks.recoverGroup(consumer, {
		changed: route,
		wants: () => route.peek(),
		replace: async () => ({
			group: replacement.mirror(),
			expiry: { expired: () => false, changed: [] },
			adopt: () => {
				route.set(false);
				adopted.resolve();
			},
			discard: () => {},
		}),
	});
	producer.writeFrame(textFrame("zero"));
	expect(await consumer.readFrame().then(frameText)).toBe("zero");
	route.set(true);

	const readable = consumer.readable();
	await adopted.promise;
	// Drain the adoption's microtasks without advancing wall-clock time.
	await new Promise<void>((resolve) => setImmediate(resolve));
	// The adopted copy ends having repeated only the frame already read.
	replacement.writeFrame(textFrame("zero"));
	replacement.finish();
	expect(consumer.done).toBe(true);
	await readable;
	expect(consumer.tryReadFrame()).toBeUndefined();
	producer.finish();
});

test("buffered frames are still readable after the group closes", async () => {
	const { producer, consumer } = pair(0n);
	producer.writeFrame(textFrame("a"));
	producer.finish();

	// Closing doesn't discard buffered frames; the blocking reader drains them before ending.
	expect(await consumer.readFrame().then(frameText)).toBe("a");
	expect(await consumer.readFrame()).toBeUndefined();
});

// One byte over the receive limit is sufficient to distinguish local writes. Each path is its own test
// and group, so the full-size deflate passes never share one test's timeout.
const LARGE = 32 * 1024 * 1024 + 1;

test("a plain frame written whole has no size cap", () => {
	const producer = new Producer(0n);
	producer.writeFrame({ payload: new Uint8Array(LARGE), timestamp: Timestamp.unscaled(producer.start) });
	expect(hooks.groupFrameCount(producer)).toBe(1);
	producer.finish();
});

test("a compressed frame written whole has no size cap", async () => {
	// A compressed frame is the writer's own buffer too, encoded whole however large.
	const producer = new Producer(0n);
	hooks.bindGroupCompression(producer, true);
	producer.writeFrame({ payload: new Uint8Array(LARGE), timestamp: Timestamp.unscaled(producer.start) });
	expect(hooks.groupFrameCount(producer)).toBe(1);
	expect((await producer.consume().readFrame())?.payload.byteLength).toBe(LARGE);
	producer.finish();
});

test("a compressed frame streamed in has no size cap", async () => {
	const producer = new Producer(0n);
	hooks.bindGroupCompression(producer, true);
	const streamed = producer.createFrame({ size: LARGE, timestamp: Timestamp.unscaled(producer.start) });
	streamed.write(new Uint8Array(LARGE));
	streamed.finish();
	expect(hooks.groupFrameCount(producer)).toBe(1);
	expect((await producer.consume().readFrame())?.payload.byteLength).toBe(LARGE);
	producer.finish();
});

test("a frame written before the track chose compression has no size cap", () => {
	const producer = new Producer(0n);
	producer.writeFrame({ payload: new Uint8Array(LARGE), timestamp: Timestamp.unscaled(producer.start) });
	hooks.bindGroupCompression(producer, true);
	expect(hooks.groupFrameCount(producer)).toBe(1);
	producer.finish();
});

test("a received slice is capped by the plain size it declares", () => {
	const MAX = 32 * 1024 * 1024;
	const group = new Producer(0n);
	hooks.bindGroupCompression(group, true);
	const write = (size: number, inflated: number) =>
		hooks.writeGroupFrame(
			group,
			{ payload: new Uint8Array(size), timestamp: Timestamp.unscaled(group.start) },
			inflated,
		);
	expect(() => write(10, MAX + 1)).toThrow(FrameTooLarge);
	expect(() => write(Encoder.bound(1000) + 1, 1000)).toThrow(FrameTooLarge);
	expect(hooks.groupFrameCount(group)).toBe(0);
	group.abort();
});

test("closing a reader ends a whole read of a stalled frame", async () => {
	const producer = new Producer(0n);
	const aborted = producer.consume();
	const closed = producer.consume();
	const open = producer.createFrame({ size: 10, timestamp: Timestamp.unscaled(producer.start) });
	open.write(new Uint8Array(4));
	const failing = aborted.readFrame();
	const ending = closed.readFrame();
	await yieldNow();
	hooks.releaseGroupReader(aborted, new Error("cancelled"));
	closed.close();
	await expect(failing).rejects.toThrow("cancelled");
	expect(await ending).toBeUndefined();
	// The producer and its other readers are untouched.
	const live = producer.consume();
	open.write(new Uint8Array(6));
	open.finish();
	expect((await live.readFrame())?.payload.byteLength).toBe(10);
	producer.finish();
});

// A deterministic byte at each frame offset, so a reordered or dropped chunk shows.
function pattern(offset: number, size: number): Uint8Array {
	const out = new Uint8Array(size);
	for (let i = 0; i < size; i++) out[i] = (offset + i) % 251;
	return out;
}

test("a frame many times the tail streams through a reader that keeps up", async () => {
	const MiB = 1024 * 1024;
	const size = 96 * MiB + 123;
	const producer = new Producer(0n);
	const reader = producer.consume();
	const open = producer.createFrame({ size, timestamp: Timestamp.unscaled(producer.start) });
	const frame = await reader.nextFrame();
	expect(frame?.index).toBe(0);
	expect(frame?.size).toBe(size);

	let read = 0;
	for (let written = 0; written < size; ) {
		const n = Math.min(size - written, 300 * 1024);
		open.write(pattern(written, n));
		written += n;
		expect(hooks.groupCacheBytes(producer)).toBeLessThanOrEqual(32 * MiB + MiB);
		for (;;) {
			if (read === written) break;
			const chunk = await frame?.readChunk();
			if (!chunk) throw new Error("ended early");
			expect(chunk).toEqual(pattern(read, chunk.byteLength));
			read += chunk.byteLength;
		}
	}
	open.finish();
	expect(await frame?.readChunk()).toBeUndefined();
	expect(frame?.created).toBeDefined();
	// The head was shed, so nobody can read it whole any more.
	await expect(producer.consume().readFrame()).rejects.toMatchObject({ code: StreamCode.Evicted });
	producer.finish();
	expect(await reader.nextFrame()).toBeUndefined();
});

test("a reader that falls a tail behind inside a frame is evicted there", async () => {
	const MiB = 1024 * 1024;
	const producer = new Producer(0n);
	const slow = producer.consume();
	const waiting = producer.consume();
	const open = producer.createFrame({ size: 64 * MiB, timestamp: Timestamp.unscaled(producer.start) });
	const frame = await slow.nextFrame();
	for (let written = 0; written < 40 * MiB; written += MiB) open.write(pattern(written, MiB));
	// A reader that had not taken the frame can no longer start it.
	await expect(waiting.readFrame()).rejects.toMatchObject({ code: StreamCode.Evicted });
	await expect(frame?.readChunk()).rejects.toMatchObject({ code: StreamCode.Evicted });
	hooks.abortGroup(producer, new Error("done"));
});

test("a whole read of a frame being written collects it as it streams", async () => {
	const MiB = 1024 * 1024;
	const size = 40 * MiB;
	const producer = new Producer(0n);
	const reader = producer.consume();
	const open = producer.createFrame({ size, timestamp: Timestamp.unscaled(producer.start) });
	expect(reader.tryReadFrame()).toBeUndefined();
	const whole = reader.readFrame();
	for (let written = 0; written < size; written += MiB) {
		open.write(pattern(written, MiB));
		await yieldNow();
	}
	open.finish();
	const frame = await whole;
	expect(frame?.payload.byteLength).toBe(size);
	expect(frame?.payload.subarray(size - 10)).toEqual(pattern(size - 10, 10));
	producer.finish();
});

test("a small frame written in pieces reads whole once it completes", async () => {
	const producer = new Producer(0n);
	const reader = producer.consume();
	const readable = reader.readable();
	const open = producer.createFrame({ size: 6, timestamp: Timestamp.unscaled(producer.start) });
	expect(() => producer.writeFrame(textFrame("x"))).toThrow("a frame is still being written");
	open.write(new TextEncoder().encode("abc"));
	expect(reader.tryReadFrame()).toBeUndefined();
	expect(() => open.finish()).toThrow(RangeError);
	expect(() => open.write(new Uint8Array(4))).toThrow(RangeError);
	open.write(new TextEncoder().encode("def"));
	open.finish();
	await readable;
	expect(dec.decode(reader.tryReadFrame()?.payload)).toBe("abcdef");
	producer.writeFrame(textFrame("next"));
	expect(dec.decode((await reader.readFrame())?.payload)).toBe("next");
	producer.finish();
});

test("a whole read grows with the bytes that arrive, never with the declared size", async () => {
	const producer = new Producer(0n);
	const reader = producer.consume();
	const open = producer.createFrame({ size: 2 ** 50, timestamp: Timestamp.unscaled(producer.start) });
	open.write(new Uint8Array(1));
	const whole = reader.readFrame();
	await yieldNow();
	hooks.abortGroup(producer, new Error("gone"));
	await expect(whole).rejects.toThrow("gone");
});

test("a whole read of a frame stalled partway fails with Old when its budget gives up", async () => {
	const producer = new Producer(0n);
	const reader = producer.consume();
	const expired = new Signal(false);
	hooks.expireGroup(reader, { expired: () => expired.peek(), changed: [expired] });
	const open = producer.createFrame({ size: 10, timestamp: Timestamp.unscaled(producer.start) });
	open.write(new Uint8Array(4));
	const whole = reader.readFrame();
	await yieldNow();
	expired.set(true);
	await expect(whole).rejects.toMatchObject({ code: StreamCode.Old });
	hooks.abortGroup(producer, new Error("done"));
});

test("a frame written whole in one piece stays the writer's buffer", async () => {
	const producer = new Producer(0n);
	const reader = producer.consume();
	const payload = new Uint8Array(3 * 1024 * 1024);
	const open = producer.createFrame({ size: payload.byteLength, timestamp: Timestamp.unscaled(producer.start) });
	open.write(payload);
	open.finish();
	const frame = await reader.nextFrame();
	expect(await frame?.readChunk()).toBe(payload);
	producer.finish();
});

test("ending a group mid-frame fails the frame and its readers", async () => {
	const producer = new Producer(0n);
	const reader = producer.consume();
	const open = producer.createFrame({ size: 10, timestamp: Timestamp.unscaled(producer.start) });
	open.write(new Uint8Array(4));
	const frame = await reader.nextFrame();
	expect((await frame?.readChunk())?.byteLength).toBe(4);
	producer.finish();
	await expect(frame?.readChunk()).rejects.toThrow("group finished while a frame was being written");
	expect(() => open.write(new Uint8Array(1))).toThrow("group is closed");
	await expect(reader.nextFrame()).rejects.toThrow("group finished while a frame was being written");
});

test("a frame read whole through nextFrame returns its payload once", async () => {
	const producer = new Producer(0n);
	const reader = producer.consume();
	producer.writeFrame(textFrame("hello"));
	const frame = await reader.nextFrame();
	expect(frame?.size).toBe(5);
	expect(dec.decode(await frame?.readAll())).toBe("hello");
	expect(await frame?.readChunk()).toBeUndefined();
	producer.finish();
});

test("a group that ends on its own abandons the replacement it asked for", async () => {
	const producer = new Producer(0n);
	const consumer = producer.mirror();
	const route = new Signal(0);
	let signal: AbortSignal | undefined;
	hooks.recoverGroup(consumer, {
		changed: route,
		// A stall looks past the copy once the route moved.
		wants: (cause) => cause.kind === "failed" || route.peek() > 0,
		replace: (_index, _failed, abort) => {
			signal = abort;
			return new Promise(() => {});
		},
	});
	producer.writeFrame({ payload: new Uint8Array([0]), timestamp: Timestamp.unscaled(producer.start) });
	await consumer.readFrame();

	route.set(1);
	const read = consumer.readFrame();
	await yieldNow();
	expect(signal?.aborted).toBe(false);

	// Whole, so no other route holds more of it.
	producer.finishAt(1n);
	expect(await read).toBeUndefined();
	expect(signal?.aborted).toBe(true);
});

test.each([false, true])("a group ending beside its replacement discards it (consumer close: %p)", async (close) => {
	const producer = new Producer(0n);
	const consumer = producer.mirror();
	const route = new Signal(0);
	const replacement = new Producer(0n);
	let resolve: ((value: Replacement) => void) | undefined;
	let adopted = false;
	let discarded = false;
	let released = 0;
	const requested = Promise.withResolvers<void>();
	hooks.recoverGroup(consumer, {
		changed: route,
		close: () => {
			released++;
		},
		wants: (cause) => cause.kind === "failed" || route.peek() > 0,
		replace: () =>
			new Promise((r) => {
				resolve = r;
				requested.resolve();
			}),
	});
	producer.writeFrame({ payload: new Uint8Array([0]), timestamp: Timestamp.unscaled(producer.start) });
	await consumer.readFrame();

	route.set(1);
	const read = consumer.readFrame();
	await requested.promise;
	// Both land before the read looks again.
	resolve?.({
		group: replacement.mirror(),
		expiry: { expired: () => false, changed: [] },
		adopt: () => {
			adopted = true;
		},
		discard: () => {
			discarded = true;
		},
	});
	if (close) {
		consumer.close();
		consumer.close();
		expect(released).toBe(1);
	} else {
		producer.finishAt(1n);
	}
	expect(await read).toBeUndefined();
	expect(adopted).toBe(false);
	expect(discarded).toBe(true);
});

test("a group recovered twice reads on and settles", async () => {
	const producer = new Producer(0n);
	const consumer = producer.mirror();
	const route = new Signal(0);
	const replacements = [new Producer(0n), new Producer(0n)];
	let next = 0;
	hooks.recoverGroup(consumer, {
		changed: route,
		wants: (cause) => cause.kind === "failed",
		replace: async () => ({
			group: replacements[next++].mirror(),
			expiry: { expired: () => false, changed: [] },
			adopt: () => {},
			discard: () => {},
		}),
	});
	void consumer.closed;
	producer.writeFrame({ payload: new Uint8Array([0]), timestamp: Timestamp.unscaled(producer.start) });
	await consumer.readFrame();

	// Two failures in a row: each moves the group to the next copy.
	hooks.abortGroup(producer, new Error("route failed"));
	replacements[0].writeFrame({
		payload: new Uint8Array([0]),
		timestamp: Timestamp.unscaled(replacements[0].start),
	});
	replacements[0].writeFrame({
		payload: new Uint8Array([1]),
		timestamp: Timestamp.unscaled(replacements[0].start),
	});
	expect((await consumer.readFrame())?.payload[0]).toBe(1);
	hooks.abortGroup(replacements[0], new Error("route failed"));
	for (const payload of [0, 1, 2])
		replacements[1].writeFrame({
			payload: new Uint8Array([payload]),
			timestamp: Timestamp.unscaled(replacements[1].start),
		});
	replacements[1].finish();
	expect((await consumer.readFrame())?.payload[0]).toBe(2);
	expect(await consumer.readFrame()).toBeUndefined();
	expect(await consumer.closed).toBeNull();
});

test("a streamed frame resumes its unread suffix after a route switch", async () => {
	const producer = new Producer(0n);
	const consumer = producer.mirror();
	const replacement = new Producer(0n);
	hooks.recoverGroup(consumer, {
		changed: new Signal(0),
		wants: (cause) => cause.kind === "failed",
		replace: async () => ({
			group: replacement.mirror(),
			expiry: { expired: () => false, changed: [] },
			adopt: () => {},
			discard: () => {},
		}),
	});
	const at = Timestamp.unscaled(producer.start);
	const open = producer.createFrame({ size: 6, timestamp: at });
	const frame = await consumer.nextFrame();
	open.write(new TextEncoder().encode("abc"));
	const first = await frame?.readChunk();
	expect(new TextDecoder().decode(first)).toBe("abc");
	hooks.abortGroup(producer, new Error("route failed"));
	replacement.writeFrame(textFrame("abcdef", at));
	replacement.finish();
	const second = await frame?.readChunk();
	expect(new TextDecoder().decode(second)).toBe("def");
	expect(await frame?.readChunk()).toBeUndefined();
});

test("a whole read resumes a cut frame and rejects a changed size", async () => {
	const producer = new Producer(0n);
	const consumer = producer.mirror();
	const replacement = new Producer(0n);
	hooks.recoverGroup(consumer, {
		changed: new Signal(0),
		wants: (cause) => cause.kind === "failed",
		replace: async () => ({
			group: replacement.mirror(),
			expiry: { expired: () => false, changed: [] },
			adopt: () => {},
			discard: () => {},
		}),
	});
	const at = Timestamp.unscaled(producer.start);
	const open = producer.createFrame({ size: 6, timestamp: at });
	const read = consumer.readFrame();
	open.write(new TextEncoder().encode("abc"));
	hooks.abortGroup(producer, new Error("route failed"));
	replacement.writeFrame(textFrame("wrong", at));
	replacement.finish();
	await expect(read).rejects.toBeInstanceOf(ProtocolViolation);
});

// A metadata Group Stream reads headers alone, so a copy that fails partway through a frame
// leaves no payload torn, and the group reads on from the route that replaced it.
test("a header read takes a frame cut short without tearing it", async () => {
	const producer = new Producer(0n);
	const consumer = producer.mirror();
	const replacement = new Producer(0n);
	hooks.recoverGroup(consumer, {
		changed: new Signal(0),
		wants: (cause) => cause.kind === "failed",
		replace: async () => ({
			group: replacement.mirror(),
			expiry: { expired: () => false, changed: [] },
			adopt: () => {},
			discard: () => {},
		}),
	});
	// A publisher races its writes against `closed`, so it exists before any read.
	const closed = consumer.closed;
	const at = Timestamp.unscaled(producer.start);
	producer.writeFrame(textFrame("a", at));
	producer.createFrame({ size: 10, timestamp: at }).write(new Uint8Array(4));
	hooks.abortGroup(producer, new Error("route failed"));

	const header = () => hooks.readGroupFrame(consumer, false, 0, true);
	expect((await header())?.index).toBe(0);
	const cut = await header();
	expect(cut?.index).toBe(1);
	expect(cut?.chunks?.size).toBe(10);
	expect(closed.peek()).toBeUndefined();

	for (const text of ["a", "0123456789", "c"]) replacement.writeFrame(textFrame(text, at));
	replacement.finish();
	expect((await header())?.index).toBe(2);
	expect(await header()).toBeUndefined();
	expect(await closed).toBeNull();
});

test("a stalled group whose copy then fails asks again with the failure", async () => {
	const producer = new Producer(0n);
	const consumer = producer.mirror();
	const route = new Signal(0);
	const verdict = new Error("refused");
	hooks.recoverGroup(consumer, {
		changed: route,
		wants: (cause) => cause.kind === "failed" || route.peek() > 0,
		// A stall waits for the route; a failure gets the route's verdict.
		replace: (_index, cause) => (cause.kind === "failed" ? Promise.reject(verdict) : new Promise(() => {})),
	});
	producer.writeFrame({ payload: new Uint8Array([0]), timestamp: Timestamp.unscaled(producer.start) });
	await consumer.readFrame();

	route.set(1);
	const read = consumer.readFrame();
	await yieldNow();
	hooks.abortGroup(producer, new Error("route failed"));
	await expect(read).rejects.toBe(verdict);
});

test.each([false, true])("an open DEFLATE header wins a stalled read's race (replacement ready: %s)", async (ready) => {
	const producer = new Producer(0n);
	hooks.bindGroupCompression(producer, true);
	const consumer = producer.mirror();
	const payload = producer.mirror();
	const alternate = new Producer(0n);
	const replace = Promise.withResolvers<Replacement>();
	let adopted = false;
	let discarded = false;
	const replacement = {
		group: alternate.mirror(),
		expiry: { expired: () => false, changed: [] },
		adopt: () => {
			adopted = true;
		},
		discard: () => {
			discarded = true;
		},
	};
	hooks.recoverGroup(consumer, {
		changed: new Signal(0),
		wants: (cause) => cause.kind === "stalled",
		replace: () => replace.promise,
	});
	let size: number | undefined;
	const read = hooks.readGroupFrame(consumer, true, 0, true).then((frame) => {
		size = frame?.inflated;
	});
	let payloadReady = false;
	const body = payload.readFrame().then((frame) => {
		payloadReady = true;
		return frame;
	});
	if (ready) replace.resolve(replacement);
	const frame = producer.createFrame({ size: 1, timestamp: Timestamp.fromMillis(0) });
	await yieldNow();
	expect(size).toBe(1);
	await read;
	expect(payloadReady).toBe(false);
	expect(adopted).toBe(false);
	if (ready) expect(discarded).toBe(true);
	frame.write(new Uint8Array([7]));
	frame.finish().finish();
	expect((await body)?.payload).toEqual(new Uint8Array([7]));
	consumer.close();
	if (!ready) replace.resolve(replacement);
	alternate.finish();
});

test("a drained unfinished group fails with Old when its budget gives up", async () => {
	const { producer, consumer } = pair(0n);
	producer.writeFrame(textFrame("a"));
	const expired = new Signal(false);
	hooks.expireGroup(consumer, { expired: () => expired.peek(), changed: [expired] });

	expect(await consumer.readFrame().then(frameText)).toBe("a");
	const pending = consumer.readFrame();
	expired.set(true);

	// The producer never finished the group, so a clean end would pass the prefix off as whole.
	const err = await pending.then(
		() => undefined,
		(e: unknown) => e,
	);
	expect(err).toBeInstanceOf(StreamError);
	expect((err as StreamError).code).toBe(StreamCode.Old);
	await expect(consumer.readFrame()).rejects.toBe(err);
	expect(consumer.done).toBe(true);
	expect(await consumer.closed).toBe(err as StreamError);
});

test("a stored replacement cannot introduce an inflated length at the same size", async () => {
	const timestamp = Timestamp.unscaled(0n);
	const original = new Producer(0n);
	const reader = original.mirror();
	const replacement = new Producer(0n);
	hooks.bindGroupCompression(replacement, true);
	const plain = new Uint8Array(16);
	const payload = new Encoder().frame(plain);
	hooks.writeGroupFrame(replacement, { payload, timestamp }, plain.length);
	replacement.finish();
	hooks.recoverGroup(reader, {
		changed: new Signal(0),
		wants: (cause) => cause.kind === "failed",
		replace: async () => ({
			group: replacement.mirror(),
			expiry: { expired: () => false, changed: [] },
			adopt: () => {
				throw new Error("adopted an incompatible frame");
			},
			discard: () => {},
		}),
	});
	const open = original.createFrame({ size: payload.length, timestamp });
	open.write(payload.subarray(0, 1));
	const chunks = (await hooks.readGroupFrame(reader, true))?.chunks;
	expect(await chunks?.readChunk()).toEqual(payload.subarray(0, 1));
	original.abort();
	await expect(chunks?.readChunk()).rejects.toBeInstanceOf(ProtocolViolation);
	expect(await reader.closed).toBeInstanceOf(ProtocolViolation);
});

test.each([true, false])("a speculative fetch survives old-route chunks (refused %p)", async (refused) => {
	const source = new Producer(0n);
	const reader = source.consume();
	const timestamp = Timestamp.unscaled(0n);
	const open = source.createFrame({ size: 4, timestamp });
	let asks = 0;
	const answer = Promise.withResolvers<Replacement>();
	hooks.recoverGroup(reader, {
		changed: new Signal(0),
		wants: () => true,
		replace: async () => {
			asks++;
			if (refused) throw new StreamError(StreamCode.NotFound);
			return answer.promise;
		},
	});
	const frame = await reader.nextFrame();
	for (let i = 0; i < 4; i++) {
		const reading = frame?.readChunk();
		await yieldNow();
		open.write(new Uint8Array([i]));
		expect(await reading).toEqual(new Uint8Array([i]));
	}
	open.finish();
	source.finish();
	expect(await frame?.readChunk()).toBeUndefined();
	expect(asks).toBe(1);
	reader.close();
});

test.each([true, false])("a refused replay still observes expiry (replacement %p)", async (replacement) => {
	const source = new Producer(0n);
	const reader = source.consume();
	const shorter = new Producer(0n);
	shorter.finish();
	const expired = new Signal(false);
	const expiry = { expired: () => expired.peek(), changed: [expired] };
	if (!replacement) hooks.expireGroup(reader, expiry);
	hooks.recoverGroup(reader, {
		changed: new Signal(0),
		wants: () => true,
		replace: async () => ({
			group: shorter.consume(),
			expiry: replacement ? expiry : { expired: () => false, changed: [] },
			adopt: () => {},
			discard: () => {},
		}),
	});
	const open = source.createFrame({ size: 2, timestamp: Timestamp.unscaled(0n) });
	const frame = await reader.nextFrame();
	const read = frame?.readChunk();
	const result = read?.catch((err: unknown) => err);
	await yieldNow();
	expired.set(true);
	await yieldNow();
	open.write(new Uint8Array(1));
	expect(await result).toMatchObject({ code: StreamCode.Old });
	source.abort();
	reader.close();
});
