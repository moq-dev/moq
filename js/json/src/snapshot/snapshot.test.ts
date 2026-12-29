import { afterEach, beforeEach, expect, spyOn, test } from "bun:test";
import { Duration, type Installed, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Errors as NetError, StreamCode, Time, Track } from "@moq/net";
import * as z from "zod/mini";
import { hooks } from "../../../net/src/internal.ts";
import { key, resetKeys } from "../key.test-util.ts";
import { Consumer } from "./consumer.ts";
import { Encoder } from "./encoder.ts";
import { Producer } from "./producer.ts";

let clock: Manual;
let installed: Installed;
beforeEach(() => {
	resetKeys();
	clock = new Manual();
	installed = clock.install();
});
afterEach(() => {
	installed.close();
});

type Value = Record<string, unknown>;

// These tests inspect complete finished timelines through raw ordered reads, so they read history
// instead of the transport's live-edge default. A snapshot consumer ignores it.
const HISTORY: Track.Subscription = { ranges: [{}] };

// Reconstruct every state a consumer reading `track` yields from `next()`, in order.
async function drain(track: Track.Producer | Consumer<Value>): Promise<Value[]> {
	const out: Value[] = [];
	for await (const { value } of reader(track)) out.push(value);
	return out;
}

// Reconstruct every state a consumer reading `track` yields from `latest()`, in order.
async function drainLatest(track: Track.Producer | Consumer<Value>): Promise<Value[]> {
	const consumer = reader(track);
	const out: Value[] = [];
	for (let state = await consumer.latest(); state; state = await consumer.latest()) out.push(state.value);
	return out;
}

function reader(track: Track.Producer | Consumer<Value>): Consumer<Value> {
	return track instanceof Consumer ? track : new Consumer<Value>({ track });
}

// Inspect the published layout via the public API: the frame count of each group, in order.
// The track must be finished first so group/frame reads terminate.
async function structure(track: Track.Ordered): Promise<number[]> {
	const counts: number[] = [];
	for (;;) {
		const group = await track.nextGroup();
		if (!group) break;

		let frames = 0;
		while ((await group.readFrame()) !== undefined) frames++;
		counts.push(frames);
	}
	return counts;
}

test("a cut makes the next update a snapshot group", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track, deltas: true });
	producer.update({ a: 1, b: 1 }, key());
	producer.update({ a: 1, b: 2 }, key());
	producer.cut();
	producer.update({ a: 1, b: 3 }, key());
	producer.finish();

	// The ratio would have kept every update in one group; the cut rolled it anyway. The replacement
	// opens with a full snapshot, so it is one frame rather than a delta appended to the first group.
	expect(await structure(track.subscribe(HISTORY).ordered())).toEqual([2, 1]);
	expect(await drain(track)).toEqual([{ a: 1, b: 3 }]);
});

test("a snapshot consumer ends when its producer closes unfinished", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track, deltas: true });
	producer.update({ value: 1 }, key());
	const consumer = new Consumer<Value>({ track });
	try {
		expect((await consumer.next())?.value).toEqual({ value: 1 });
		const pending = consumer.next();
		await yieldNow();
		producer.close();
		await expect(pending).rejects.toBeInstanceOf(NetError.Dropped);
	} finally {
		consumer.close();
		producer.close();
	}
});

test("a cut republishes an unchanged value", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track, deltas: true });
	producer.update({ a: 1 }, key());
	producer.cut();

	// An unchanged value normally writes nothing. After a cut it must still open the replacement
	// group, or the value would only exist in a group no new consumer reads.
	producer.update({ a: 1 }, key());
	producer.finish();

	expect(await structure(track.subscribe(HISTORY).ordered())).toEqual([1, 1]);
});

test("a cut opens no replacement group", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track, deltas: true });
	producer.update({ a: 1 }, key());
	producer.cut();
	producer.finish();

	// Cutting closes the open group and stops there: no empty group for a consumer to advance into.
	expect(await structure(track.subscribe(HISTORY).ordered())).toEqual([1]);
});

test("a cut is idempotent", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track, deltas: true });

	// Nothing published yet, so there is no group to cut.
	producer.cut();
	producer.cut();
	producer.update({ a: 1 }, key());

	// And a repeated cut rolls once, not once per call.
	producer.cut();
	producer.cut();
	producer.update({ a: 2 }, key());
	producer.finish();

	expect(await structure(track.subscribe(HISTORY).ordered())).toEqual([1, 1]);
});

test("deltas off declares where an untimed snapshot ends", async () => {
	const track = new Track.Producer("test", {});
	const producer = new Producer<Value>({ track, deltas: false });
	producer.update({ a: 1 }, Time.Timestamp.unscaled(0));
	const group = await track.subscribe().ordered().nextGroup();
	await group?.readFrame();
	expect(await group?.readFrame()).toBeUndefined();
	expect(group?.end).toBe(1n);
});

test("a cut is inert without deltas", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track, deltas: false });
	producer.update({ a: 1 }, key());

	// With deltas off every frame already closes its own group, so there is never one to cut.
	producer.cut();
	producer.update({ a: 2 }, key());
	producer.finish();

	expect(await structure(track.subscribe(HISTORY).ordered())).toEqual([1, 1]);
});

test("deltas off: a snapshot group per change", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track, deltas: false });
	const consumer = new Consumer<Value>({ track });
	producer.update({ a: 1 }, key());
	expect((await consumer.next())?.value).toEqual({ a: 1 });
	producer.update({ a: 2 }, key());
	expect((await consumer.next())?.value).toEqual({ a: 2 });
	producer.finish();

	// Two changes => two single-frame snapshot groups. A reader arriving after both reads only the
	// newest: the older group holds superseded state (mirrors the Rust consumer).
	expect(await structure(track.subscribe(HISTORY).ordered())).toEqual([1, 1]);
	expect(await drain(track)).toEqual([{ a: 2 }]);
	expect(await drainLatest(track)).toEqual([{ a: 2 }]);
});

// `latest()` holding a group must jump when a newer snapshot group rolls: the
// buffered deltas in the held group only reconstruct superseded state, and every
// group restarts from a full snapshot (mirrors the Rust consumer, which drains to
// the newest group on every poll).
test("latest abandons a held group when a newer snapshot group rolls", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track });
	const consumer = new Consumer<Value>({ track });

	producer.update({ a: 1 }, key());
	expect((await consumer.latest())?.value).toEqual({ a: 1 });

	// A delta lands in the held group, then a cut rolls a new snapshot group.
	producer.update({ a: 2 }, key());
	producer.cut();
	producer.update({ a: 3 }, key());
	producer.finish();

	expect((await consumer.latest())?.value).toEqual({ a: 3 });
	expect(await consumer.latest()).toBeUndefined();
});

// Skipping to the head reads the newest snapshot group.
test("latest reads the newest snapshot group", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track, deltas: false });
	const consumer = new Consumer<Value>({ track });

	for (let n = 0; n < 4; n++) producer.update({ a: n }, key());
	expect((await consumer.latest())?.value).toEqual({ a: 3 });
	producer.finish();
});

// `next()` reads the held group's buffered frames before the newer one.
test("next reads a held group out before a newer snapshot group", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track });
	const consumer = new Consumer<Value>({ track });

	producer.update({ a: 1 }, key());
	expect((await consumer.next())?.value).toEqual({ a: 1 });

	producer.update({ a: 2 }, key());
	producer.cut();
	producer.update({ a: 3 }, key());
	producer.finish();

	expect((await consumer.next())?.value).toEqual({ a: 2 });
	expect((await consumer.next())?.value).toEqual({ a: 3 });
	expect(await consumer.next()).toBeUndefined();
});

// A snapshot is superseded the moment a newer one exists, so the consumer subscribes at a zero
// budget whatever another reader of the track asks for: a reader that falls behind jumps to the
// newest group.
test("next skips every superseded group, whatever budget another reader asks for", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MILLI, maxAge: null });
	const producer = new Producer<Value>({ track, deltas: false });
	for (let n = 1; n <= 3; n++) producer.update({ n }, Time.Timestamp.fromMillis(n * 1_000));
	producer.finish();

	for (const max of [Duration.ZERO, Duration.millis(500), Duration.millis(30_000), null]) {
		const other = track.subscribe({ ranges: [{ start: { live: { min: null, max } } }] });
		expect(await drain(track)).toEqual([{ n: 3 }]);
		other.close();
	}
});

// The track hands a reader every group that landed since it joined, so the consumer skips to the newest
// itself. One reading a window of history it was handed reads every snapshot. Mirrors the Rust
// `a_reader_that_falls_behind_jumps_to_the_newest_group`.
test("next jumps to the newest group after falling behind, unless it reads history", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MILLI, maxAge: null });
	const producer = new Producer<Value>({ track, deltas: false });
	const live = new Consumer<Value>({ track });
	const sub = track.subscribe(HISTORY);
	const history = new Consumer<Value>({ track: { subscribe: () => sub } });
	producer.update({ n: 0 }, Time.Timestamp.fromMillis(0));
	expect((await live.next())?.value).toEqual({ n: 0 });
	for (let n = 1; n <= 5; n++) producer.update({ n }, Time.Timestamp.fromMillis(n * 50));
	producer.finish();
	expect(await drain(live)).toEqual([{ n: 5 }]);
	expect(await drain(history)).toEqual([0, 1, 2, 3, 4, 5].map((n) => ({ n })));
});

test("a reader retunes its subscription and delay", () => {
	const track = new Track.Producer("test", { maxAge: null });
	const live = (ms: number) => ({ start: { live: { min: null, max: Duration.millis(ms) } }, priority: 3 });
	const consumer = new Consumer<Value>({
		track,
		subscription: { ranges: [live(10)] },
		delay: Duration.millis(100),
	});
	const range = () => track.subscription.peek()?.ranges?.[0];
	// The delay replaces the live max.
	expect(range()).toEqual(live(100));
	consumer.setDelay(Duration.millis(1_000));
	expect(range()).toEqual(live(1_000));
	// A delay set outlives the subscription it was set over, which it leaves as asked.
	consumer.update({ ranges: [live(20)] });
	expect(range()).toEqual(live(1_000));
	consumer.setDelay();
	expect(range()).toEqual(live(20));
	// Only a live join has a delay to replace.
	consumer.setDelay(Duration.millis(50));
	consumer.update({ ranges: [{ priority: 3 }] });
	expect(range()?.start).toBeUndefined();
	consumer.close();
});

// A session-fed track owes the groups between its arrivals. A snapshot reader never waits on one:
// group 2 arriving while group 1 is still owed supersedes it at once, whatever budget another
// reader of the track, such as the caller's own, asks for.
test("reads skip a group the subscription still owes", async () => {
	// Time never moves, so a read that waited on the owed group would hang the test.
	try {
		for (const max of [Duration.ZERO, Duration.millis(1_000), null]) {
			const track = new Track.Producer("test", { maxAge: null });
			hooks.receiveTrack(track);
			const other = track.subscribe({ ranges: [{ start: { live: { min: null, max } } }] });
			const latest = new Consumer<Value>({ track });
			const next = new Consumer<Value>({ track });
			const put = (sequence: bigint) => {
				// Out of order on a received copy, as a session writes it.
				const group = hooks.createGroup(track, {
					payload: new TextEncoder().encode(`{"n":${sequence}}`),
					timestamp: Time.Timestamp.unscaled(sequence),
				});
				group.finish();
			};

			put(0n);
			expect((await latest.latest())?.value).toEqual({ n: 0 });
			expect((await next.next())?.value).toEqual({ n: 0 });
			const reads = [latest.latest(), next.next()];
			await clock.advance(Duration.ZERO);
			put(2n);
			expect((await Promise.all(reads)).map((state) => state?.value)).toEqual([{ n: 2 }, { n: 2 }]);

			// The owed group landing late is superseded, not delivered.
			put(1n);
			const ends = [latest.latest(), next.next()];
			track.finish();
			expect(await Promise.all(ends)).toEqual([undefined, undefined]);
			other.close();
			track.close();
		}
	} finally {
	}
});

// Closing the consumer ends a read already waiting, and every later one, without touching the
// group it was reading.
test("close ends a pending read", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track });
	const consumer = new Consumer<Value>({ track });
	producer.update({ a: 1 }, key());
	expect((await consumer.latest())?.value).toEqual({ a: 1 });

	const pending = [consumer.latest(), consumer.next()];
	producer.update({ a: 2 }, key());
	consumer.close();
	expect(await Promise.all(pending)).toEqual([undefined, undefined]);
	// The subscription the consumer owned is gone.
	expect(track.demand().wanted.peek()).toBe(false);
	expect(await consumer.latest()).toBeUndefined();
	producer.finish();
});

// Reads share the consumer's group and decoder, so a read waiting on a group must finish before a
// later read moves on: otherwise the old group's delta lands on the newer group's snapshot.
test("overlapping reads take turns", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track });
	const consumer = new Consumer<Value>({ track });
	producer.update({ a: 1, keep: true }, key());
	expect((await consumer.next())?.value).toEqual({ a: 1, keep: true });

	const reading = consumer.next();
	producer.update({ a: 2, keep: true }, key());
	producer.cut();
	producer.update({ b: 3 }, key());
	const latest = consumer.latest();
	expect((await reading)?.value).toEqual({ a: 2, keep: true });
	expect((await latest)?.value).toEqual({ b: 3 });
	producer.finish();
});

test("live consumer sees each update", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track });
	const consumer = new Consumer<Value>({ track });

	for (let n = 1; n <= 3; n++) {
		producer.update({ a: n }, key());
		expect((await consumer.next())?.value).toEqual({ a: n });
	}
});

test("keys up to the safe number range open their groups", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track });
	const consumer = new Consumer<Value>({ track });
	const top = BigInt(Number.MAX_SAFE_INTEGER);

	producer.update({ a: 1 }, Time.Timestamp.unscaled(top - 1n));
	expect(track.largest()?.group).toBe(top - 1n);
	expect((await consumer.next())?.value).toEqual({ a: 1 });
	producer.update({ a: 2 }, Time.Timestamp.unscaled(top));
	expect((await consumer.next())?.value).toEqual({ a: 2 });
	// Past it, no unscaled timestamp holds the key.
	expect(() => Time.Timestamp.unscaled(top + 1n)).toThrow(RangeError);
});

test("unchanged value writes nothing", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track });
	producer.update({ a: 1 }, key());
	producer.update({ a: 1 }, key());
	producer.finish();

	expect(await structure(track.subscribe().ordered())).toEqual([1]);
});

test("deltas share one group", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track, deltas: true });
	producer.update({ a: 1, b: 1 }, key());
	producer.update({ a: 1, b: 2 }, key());
	producer.update({ a: 1, b: 3 }, key());
	producer.finish();

	// All updates fit in a single group as snapshot + two deltas.
	expect(await structure(track.subscribe().ordered())).toEqual([3]);
});

test("deltas reconstruct to the final value", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track, deltas: true });
	producer.update({ a: 1, b: 1 }, key());
	producer.update({ a: 1, b: 2 }, key());
	producer.update({ a: 5, b: 2 }, key());
	producer.finish();

	expect((await drain(track)).at(-1)).toEqual({ a: 5, b: 2 });
});

// `mutate()` edits the shared document: multiple owners edit one producer, each touching its own
// keys, and each call publishes. This is how the catalog producer is extended (e.g. an scte35
// section) without a single owner having to rebuild the whole document.
test("mutate composes independent owners", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track, initial: {} });
	const consumer = new Consumer<Value>({ track });

	producer.mutate((v) => {
		v.video = "v1";
	}, key());
	expect((await consumer.next())?.value).toEqual({ video: "v1" });

	// A second owner starts from the latest value and adds its own key without clobbering the first.
	producer.mutate((v) => {
		v.scte35 = { id: 1 };
	}, key());
	expect((await consumer.next())?.value).toEqual({ video: "v1", scte35: { id: 1 } });
});

test("mutate starts from the configured initial value", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track, initial: {} });
	const consumer = new Consumer<Value>({ track });

	producer.mutate((v) => {
		v.a = 1;
	}, key());
	expect((await consumer.next())?.value).toEqual({ a: 1 });
});

// JSON null is a published value: mutate must hand it over rather than the stale `initial`, and
// must not refuse it as if nothing had been published.
test("mutate starts from a published null", async () => {
	for (const initial of [undefined, { a: 1 }]) {
		const track = new Track.Producer("test", { maxAge: null });
		const producer = new Producer<Value | null>({ track, initial });
		producer.update(null, key());

		let seen: Value | null | undefined;
		producer.mutate((v) => {
			seen = v;
		}, key());
		expect(seen).toBeNull();
		producer.finish();
		const consumer = new Consumer<Value | null>({ track });
		const states: (Value | null)[] = [];
		for (let state = await consumer.latest(); state; state = await consumer.latest()) states.push(state.value);
		expect(states).toEqual([null]);
	}
});

// A rejected edit never reached the wire, so the next owner starts from the last value that did.
// Carrying the rejected edit forward would fail every later publish the same way. (Mirrors the Rust
// `a_rejected_edit_leaves_modify_at_the_last_written_value`.)
test("a rejected mutate leaves the value at the last one written", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track, initial: {} });
	producer.mutate((v) => {
		v.video = "v1";
	}, key());

	// Serializes past the group cache limit, so the frame cannot be published.
	expect(() =>
		producer.mutate((v) => {
			v.big = "x".repeat(32 * 1024 * 1024 + 1);
		}, key()),
	).toThrow(NetError.FrameTooLarge);

	producer.mutate((v) => {
		v.scte35 = 42;
	}, key());
	producer.finish();
	expect(await drainLatest(track)).toEqual([{ video: "v1", scte35: 42 }]);
});

test("mutate without a prior value or initial throws", () => {
	const producer = new Producer<Value>({ track: new Track.Producer("test", { maxAge: null }) });
	expect(() => producer.mutate(() => {}, key())).toThrow();
});

// Removing a section drops it from the reconstructed value, so a consumer detects the removal.
// Exercised with deltas on to cover the merge-patch null-deletion path.
test("mutate removes a section", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track, deltas: true, initial: {} });
	const consumer = new Consumer<Value>({ track });

	producer.mutate((v) => {
		v.a = 1;
		v.scte35 = { id: 1 };
	}, key());
	expect((await consumer.next())?.value).toEqual({ a: 1, scte35: { id: 1 } });

	producer.mutate((v) => {
		delete v.scte35;
	}, key());
	expect((await consumer.next())?.value).toEqual({ a: 1 });
});

// Let the producer see a demand change, which the signal delivers in a microtask.
async function settle(): Promise<void> {
	await new Promise<void>((resolve) => queueMicrotask(resolve));
}

// Publish `{"n":0}` through `{"n":3}`: a 7-byte snapshot and 21 bytes of deltas.
function fill(producer: Producer<Value>): void {
	for (let n = 0; n <= 3; n++) producer.update({ n }, key());
}

test("deltas never roll without a joiner", async () => {
	const track = new Track.Producer("test", { refresh: { ratio: 1 } });
	const producer = new Producer<Value>({ track });
	for (let n = 0; n <= 10; n++) producer.update({ n }, key());
	producer.finish();

	// The deltas outweigh the snapshot ten times over, but nobody joined to ask for a fresh group.
	expect(await structure(track.subscribe(HISTORY).ordered())).toEqual([11]);
});

test("a joiner over the ratio gets a fresh snapshot", async () => {
	for (const [refresh, layout] of [
		[8, [4]],
		[1, [4, 1]],
	] as const) {
		const track = new Track.Producer("test", { refresh: { ratio: refresh }, maxAge: null });
		const producer = new Producer<Value>({ track });
		fill(producer);

		// The joiner still reads the open group; the restatement serves whoever joins next.
		const joiner = track.subscribe();
		await settle();
		producer.finish();
		joiner.close();

		expect(await structure(track.subscribe(HISTORY).ordered())).toEqual([...layout]);
		expect(await drainLatest(track)).toEqual([{ n: 3 }]);
	}
});

// An interval caps how often readers make the producer restate: a subscriber's refresh waits for
// the newest group to age, then restates without a ratio to outweigh.
test("a subscriber's refresh restates the value once the interval passes", async () => {
	try {
		const refresh = { interval: Duration.secs(5) };
		const track = new Track.Producer("test", { timescale: Time.Timescale.MILLI, refresh, maxAge: null });
		const producer = new Producer<Value>({ track });
		const subscriber = track.subscribe();
		for (let n = 0; n <= 3; n++) producer.update({ n }, Time.Timestamp.fromMillis(n * 10));

		const sent = subscriber.refresh();
		await clock.advance(Duration.secs(4));
		expect(track.demand().refresh.peek()).toBe(false);
		await clock.advance(Duration.secs(1));
		// Restated as soon as it came due, which sent and answered it.
		await sent;
		expect(track.demand().refresh.peek()).toBe(false);
		producer.finish();
		subscriber.close();

		expect(await structure(track.subscribe(HISTORY).ordered())).toEqual([4, 1]);
	} finally {
	}
});

test("a refresh starts one tick after the newest edit", async () => {
	const track = new Track.Producer("test", {
		timescale: Time.Timescale.MILLI,
		refresh: { ratio: 1 },
		maxAge: null,
	});
	const producer = new Producer<Value>({ track });
	for (let n = 0; n <= 3; n++) producer.update({ n }, Time.Timestamp.fromMillis(n * 10));

	const joiner = track.subscribe();
	await settle();
	producer.finish();
	joiner.close();

	const ordered = track.subscribe(HISTORY).ordered();
	const timestamps: (number | undefined)[] = [];
	for (let group = await ordered.nextGroup(); group; group = await ordered.nextGroup()) {
		const frame = await group.readFrame();
		timestamps.push(frame?.timestamp?.asMillis());
		while ((await group.readFrame()) !== undefined) {}
	}
	// The restated group opens one tick past the last edit.
	expect(timestamps).toEqual([0, 31]);
});

// Nobody awaits a refresh, so its failure stops publishing: later updates and the finish report it,
// and the track is released, so a reader waiting past the last value ends rather than waiting on a
// producer that will never publish again.
test("a failed refresh stops publishing and releases the track", async () => {
	const track = new Track.Producer("test", {
		timescale: Time.Timescale.MILLI,
		refresh: { ratio: 1 },
		maxAge: null,
	});
	const producer = new Producer<Value>({ track });
	for (let n = 0; n <= 3; n++) producer.update({ n }, Time.Timestamp.fromMillis(n * 10));

	const failure = new Error("refused");
	const append = spyOn(Track.Producer.prototype, "appendGroup").mockImplementation(() => {
		throw failure;
	});
	const joiner = track.subscribe();
	try {
		await settle();
	} finally {
		append.mockRestore();
	}
	expect(() => producer.update({ n: 4 }, Time.Timestamp.fromMillis(40))).toThrow(failure);
	expect(() => producer.finish()).toThrow(failure);
	expect(track.closed.peek()).toBeInstanceOf(NetError.Dropped);

	// Closing after the failure changes nothing, and later calls still report the cause.
	producer.close();
	expect(() => producer.update({ n: 5 }, Time.Timestamp.fromMillis(50))).toThrow(failure);
	joiner.close();
});

// A delta may carry its group's start, but a new group must start past it, so a refresh whose newest
// timestamp is still the group's own start waits for a later update, then restates the value there. (Mirrors the Rust
// `a_refresh_after_older_updates_waits_for_a_later_one`.)
test("a refresh after older updates waits for a later one", async () => {
	const track = new Track.Producer("test", {
		timescale: Time.Timescale.MILLI,
		refresh: { ratio: 1 },
		maxAge: null,
	});
	const producer = new Producer<Value>({ track });
	// Deltas may carry their group's start; a timestamp below it is refused.
	for (const n of [0, 1, 2, 3]) producer.update({ n }, Time.Timestamp.fromMillis(30));
	expect(() => producer.update({ n: 9 }, Time.Timestamp.fromMillis(10))).toThrow(NetError.TimestampMismatch);

	const joiner = track.subscribe();
	await settle();
	// No group may share the open group's start.
	expect(track.largest()?.group).toBe(30n);

	producer.update({ n: 4 }, Time.Timestamp.fromMillis(40));
	producer.finish();
	joiner.close();

	const ordered = track.subscribe(HISTORY).ordered();
	const restated: [number | undefined, unknown][] = [];
	for (let group = await ordered.nextGroup(); group; group = await ordered.nextGroup()) {
		const frame = await group.readFrame();
		restated.push([frame?.timestamp?.asMillis(), frame && JSON.parse(new TextDecoder().decode(frame.payload))]);
		while ((await group.readFrame()) !== undefined) {}
	}
	expect(restated).toEqual([
		[30, { n: 0 }],
		[40, { n: 4 }],
	]);
});

// A scale-less refresh at the newest key written would share the open group's key, so it waits for a
// later update, then restates the value there. (Mirrors the Rust
// `a_refresh_after_older_updates_waits_for_a_later_one`.)
test("a scale-less refresh waits for an update past the open group's key", async () => {
	const track = new Track.Producer("test", { refresh: { ratio: 1 }, maxAge: null });
	const producer = new Producer<Value>({ track });
	// A snapshot and deltas, all at the open group's key.
	for (let n = 0; n <= 3; n++) producer.update({ n }, Time.Timestamp.unscaled(5n));

	const joiner = track.subscribe();
	await settle();
	expect(track.largest()?.group).toBe(5n);

	// The next update rides as a delta, and the refresh it unblocks restates the value at its key.
	producer.update({ n: 4 }, Time.Timestamp.unscaled(6n));
	producer.finish();
	joiner.close();

	const ordered = track.subscribe(HISTORY).ordered();
	const restated: [bigint, unknown][] = [];
	for (let group = await ordered.nextGroup(); group; group = await ordered.nextGroup()) {
		const frame = await group.readFrame();
		restated.push([group.start, frame && JSON.parse(new TextDecoder().decode(frame.payload))]);
		while ((await group.readFrame()) !== undefined) {}
	}
	expect(restated).toEqual([
		[5n, { n: 0 }],
		[6n, { n: 4 }],
	]);
});

// A refresh restates the last value written, never one whose update was rejected, and the next
// update rides as a delta against it. (Mirrors the Rust
// `a_refresh_after_a_rejected_update_restates_the_last_written_value`.)
test("a refresh after a rejected update restates the last written value", async () => {
	const track = new Track.Producer("test", { refresh: { ratio: 1 }, maxAge: null });
	const producer = new Producer<Value>({ track });
	fill(producer);

	// Serializes past the group cache limit, so the frame cannot be published.
	const oversized = { big: "x".repeat(32 * 1024 * 1024 + 1) };
	expect(() => producer.update(oversized, key())).toThrow(NetError.FrameTooLarge);

	const joiner = track.subscribe();
	await settle();
	producer.update({ n: 4 }, key());
	producer.finish();
	joiner.close();

	expect(await structure(track.subscribe(HISTORY).ordered())).toEqual([4, 2]);
	expect(await drain(track)).toEqual([{ n: 3 }, { n: 4 }]);
});

test("no ratio never refreshes", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track });
	fill(producer);

	const joiner = track.subscribe();
	await settle();
	producer.finish();
	joiner.close();

	expect(await structure(track.subscribe(HISTORY).ordered())).toEqual([4]);
});

test("a compressed refresh opens a fresh group", async () => {
	const track = new Track.Producer("test", { refresh: { ratio: 0 }, compression: "deflate", maxAge: null });
	const producer = new Producer<Value>({ track });
	producer.update({ a: 1, b: 1 }, key());
	producer.update({ a: 1, b: 2 }, key());

	const joiner = track.subscribe();
	await settle();
	// The change after the restatement rides as a delta in the new group.
	producer.update({ a: 1, b: 3 }, key());
	producer.finish();
	joiner.close();

	expect(await structure(track.subscribe(HISTORY).ordered())).toEqual([2, 2]);
	const consumer = new Consumer<Value>({ track });
	const values: Value[] = [];
	for await (const { value } of consumer) values.push(value);
	expect(values).toEqual([
		{ a: 1, b: 2 },
		{ a: 1, b: 3 },
	]);
});

test("array change is a wholesale delta", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track, deltas: true });
	producer.update({ list: [1, 2] }, key());
	producer.update({ list: [1, 2, 3] }, key());
	producer.finish();

	// The array is replaced wholesale in a delta, so it stays in the same group.
	expect(await structure(track.subscribe().ordered())).toEqual([2]);
});

test("a late joiner reads a buffered backlog state by state, or collapses it to the latest", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track, deltas: true });
	const subscriber = new Consumer<Value>({ track });
	const collapsed = new Consumer<Value>({ track });
	for (let n = 0; n <= 20; n++) {
		producer.update({ n }, key());
	}
	producer.finish();

	// A whole group's worth of snapshot + deltas is buffered before the consumer reads. `next()`
	// yields every state in it; `latest()` applies them all but yields only the head, once.
	expect(await drain(subscriber)).toEqual(Array.from({ length: 21 }, (_, n) => ({ n })));
	expect(await drainLatest(collapsed)).toEqual([{ n: 20 }]);
});

test("frame cap rolls snapshot", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track, deltas: true });
	// First update is the snapshot; deltas fill the group until the frame cap forces a roll.
	for (let i = 0; i <= 256; i++) {
		producer.update({ n: i }, key());
	}
	producer.finish();

	expect(await structure(track.subscribe(HISTORY).ordered())).toEqual([256, 1]);
});

test("a rejected update leaves the previous value readable", async () => {
	// A keyframe closes the previous group and publishes its replacement before writing, so
	// rejecting the frame inside writeFrame would supersede the last good value with an empty group.
	// A snapshot consumer jumps to the newest, so that value would vanish on a failed update.
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track, deltas: false });
	producer.update({ keep: true }, key());

	// Serializes past the group cache limit, so the frame cannot be published.
	const oversized = { big: "x".repeat(32 * 1024 * 1024 + 1) };
	expect(() => producer.update(oversized, key())).toThrow(NetError.FrameTooLarge);
	producer.finish();

	// A reader arriving now still finds the last good value, not an empty superseding group.
	expect(await drain(track)).toEqual([{ keep: true }]);
});

test("a delta that would overflow the snapshot rolls a new one instead", async () => {
	// A delta is only readable while its group still holds the snapshot it applies to. A patch
	// that pushes the group past the budget would abort it, leaving a late subscriber with no
	// value. Mirrors the cumulative check in the Rust encoder.
	//
	// The value is replaced rather than grown, so each snapshot fits the budget on its own while the
	// snapshot plus the patch that rewrites it does not.
	const size = 40;
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track, maxGroupBytes: 64 });

	producer.update({ v: "x".repeat(size) }, key());
	producer.update({ v: "y".repeat(size) }, key());
	producer.finish();

	// Two groups, a self-contained snapshot each, rather than one whose frame 0 was evicted.
	const subscriber = track.subscribe(HISTORY).ordered();
	expect((await subscriber.nextGroup())?.start).toBe(0n);
	expect((await subscriber.nextGroup())?.start).toBe(1n);
	expect(await subscriber.nextGroup()).toBeUndefined();

	// The newest value is readable with no earlier frame to apply it to.
	expect(await drain(track)).toEqual([{ v: "y".repeat(size) }]);
});

test("a delta that would push the snapshot out of the group's tail rolls a new group", () => {
	const encoder = new Encoder<Value>();
	// Charged about twice its size, for the compressed slice a track may keep beside it.
	const big = "x".repeat(16 * 1024 * 1024);
	let frame = encoder.update({ v: big, n: 0 });
	expect(frame?.keyframe).toBeTrue();
	frame?.commit();
	frame = encoder.update({ v: big, n: 1 });
	expect(frame?.keyframe).toBeTrue();
	frame?.commit();
});

test("a snapshot past the budget is refused", () => {
	for (const deltas of [false, true]) {
		const encoder = new Encoder<Value>({ deltas, maxGroupBytes: 100 });
		expect(() => encoder.update({ v: "x".repeat(1000) })).toThrow(NetError.FrameTooLarge);
		expect(encoder.value).toBeUndefined();
	}
});

// A publisher gives up a group a reader is still on once a newer one supersedes it, which every
// moq-lite version reports as OLD. The reader skips to the newer snapshot instead of failing.
test("snapshot consumer skips a group the publisher dropped mid-read", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MILLI });
	const consumer = new Consumer<Value>({ track });
	const first = track.appendGroup({
		payload: new TextEncoder().encode('{"v":0}'),
		timestamp: Time.Timestamp.fromMillis(1),
	});
	expect((await consumer.latest())?.value).toEqual({ v: 0 });

	const next = consumer.latest();
	hooks.abortGroup(first, new NetError.Stream(StreamCode.Old));
	track.appendGroup({ payload: new TextEncoder().encode('{"v":1}'), timestamp: Time.Timestamp.fromMillis(2) });
	expect((await next)?.value).toEqual({ v: 1 });
});

// A failed group is that group's gap, whatever it failed with: the consumer resyncs from the next
// snapshot, and only the track's own error ends it.
test("snapshot consumer reads past any failed group and ends only with the track", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MILLI });
	const consumer = new Consumer<Value>({ track });
	const group = track.appendGroup({
		payload: new TextEncoder().encode('{"ok":true}'),
		timestamp: Time.Timestamp.fromMillis(1),
	});
	expect((await consumer.next())?.value).toEqual({ ok: true });

	const next = consumer.next();
	hooks.abortGroup(group, new NetError.Stream(StreamCode.Internal));
	track.appendGroup({
		payload: new TextEncoder().encode('{"ok":false}'),
		timestamp: Time.Timestamp.fromMillis(2),
	});
	expect((await next)?.value).toEqual({ ok: false });

	hooks.abortTrack(track, new NetError.Stream(StreamCode.Internal));
	await expect(consumer.next()).rejects.toMatchObject({ code: StreamCode.Internal });
});

// A frame that fails to decode leaves no base for the rest of its group, so the consumer drops that
// group and resyncs from the next snapshot instead of ending or applying deltas to stale state.
test("snapshot consumer resyncs from the next group after a frame that fails to decode", async () => {
	const encode = (text: string) => new TextEncoder().encode(text);
	const at = (ms: number) => Time.Timestamp.fromMillis(ms);
	const bad = [
		encode('{"a":1,"a":2}'), // repeated key
		encode('{"a":'), // malformed JSON
		new Uint8Array([0x22, 0xff, 0x22]), // invalid UTF-8
	];
	// A held subscription, so `next()` reads the first group instead of skipping to the newest.
	const track = (groups: Uint8Array[][]) => {
		const track = new Track.Producer("test", { timescale: Time.Timescale.MILLI, maxAge: null });
		const consumer = new Consumer<Value>({ track, delay: Duration.millis(30_000) });
		let ms = 0;
		for (const [first, ...rest] of groups) {
			const group = track.appendGroup({ payload: first, timestamp: at(++ms) });
			for (const frame of rest) group.writeFrame({ payload: frame, timestamp: at(++ms) });
			group.finish();
		}
		track.finish();
		return consumer;
	};
	for (const payload of bad) {
		const snapshot = encode('{"keep":true,"n":0}');
		const delta = encode('{"n":1}');
		// A malformed delta drops the rest of its group; the next group's snapshot is read.
		expect(await drain(track([[snapshot, payload, delta], [encode('{"n":3}')]]))).toEqual([
			{ keep: true, n: 0 },
			{ n: 3 },
		]);
		// Catching up through a backlog yields nothing from the group it fails in.
		expect(await drainLatest(track([[snapshot, payload, delta]]))).toEqual([]);
		// A malformed snapshot: the delta after it is not applied as a snapshot.
		expect(await drain(track([[payload, delta]]))).toEqual([]);
	}
});

test("snapshot consumer skips a group whose deltas grow past maxSize", async () => {
	const encode = (text: string) => new TextEncoder().encode(text);
	const track = new Track.Producer("test", { timescale: Time.Timescale.MILLI, maxAge: null });
	// A held subscription, so `next()` reads the first group instead of skipping to the newest.
	const consumer = new Consumer<Value>({ track, delay: Duration.millis(30_000), maxSize: 13 });
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	try {
		let ms = 0;
		for (const frames of [['{"a":1}', '{"b":2}', '{"c":3}', '{"a":4}'], ['{"a":5}']]) {
			const [first, ...rest] = frames.map((text) => ({
				payload: encode(text),
				timestamp: Time.Timestamp.fromMillis(++ms),
			}));
			const group = track.appendGroup(first);
			for (const frame of rest) group.writeFrame(frame);
			group.finish();
		}
		track.finish();
		expect(await drain(consumer)).toEqual([{ a: 1 }, { a: 1, b: 2 }, { a: 5 }]);
		expect(warn).toHaveBeenCalledTimes(1);
	} finally {
		warn.mockRestore();
	}
});

test("a value that fails the schema rejects the read", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MILLI });
	const consumer = new Consumer({ track, schema: z.object({ n: z.number() }) });
	track.appendGroup({ payload: new TextEncoder().encode('{"n":"x"}'), timestamp: Time.Timestamp.fromMillis(1) });
	await expect(consumer.latest()).rejects.toBeInstanceOf(z.core.$ZodError);
});

test("a scale-less snapshot opens its group at its key, and a delta carries that key", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track, deltas: true });
	producer.update({ a: 1, b: "x".repeat(64) }, Time.Timestamp.unscaled(5n));
	// A delta names a later key, but rides in the open group under its key.
	producer.mutate((value) => {
		value.a = 2;
	}, Time.Timestamp.unscaled(9n));
	producer.finish();

	const group = await track.subscribe().ordered().nextGroup();
	expect(group?.start).toBe(5n);
	expect((await group?.readFrame())?.timestamp).toEqual(Time.Timestamp.unscaled(5n));
	expect((await group?.readFrame())?.timestamp).toEqual(Time.Timestamp.unscaled(5n));
});

test("a scale-less snapshot at a key not past the newest group is refused", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track, deltas: false });
	producer.update({ n: 0 }, Time.Timestamp.unscaled(5n));
	// Two groups never share a key, and a new one must pass the newest.
	for (const key of [5n, 4n])
		expect(() => producer.update({ n: 1 }, Time.Timestamp.unscaled(key))).toThrow(NetError.TimestampMismatch);
	producer.update({ n: 1 }, Time.Timestamp.unscaled(8n));
	producer.finish();

	const ordered = track.subscribe(HISTORY).ordered();
	const sequences: bigint[] = [];
	for (let group = await ordered.nextGroup(); group; group = await ordered.nextGroup()) sequences.push(group.start);
	expect(sequences).toEqual([5n, 8n]);
	expect(await drain(track)).toEqual([{ n: 1 }]);
});

test("an unscaled update is refused on a timed track", () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MILLI });
	const producer = new Producer<Value>({ track, deltas: true });
	expect(() => producer.update({ a: 1 }, Time.Timestamp.unscaled(0n))).toThrow(NetError.TimestampMismatch);
	producer.update({ a: 1 }, Time.Timestamp.fromMillis(1));
	producer.finish();
});

test("a capture timestamp is written on snapshots and deltas alike", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MILLI });
	const producer = new Producer<Value>({ track, deltas: true });
	producer.update({ a: 1, b: "x".repeat(64) }, Time.Timestamp.fromMillis(1_000));
	producer.update({ a: 2, b: "x".repeat(64) }, Time.Timestamp.fromMillis(2_000));
	producer.finish();

	const group = await track.subscribe().ordered().nextGroup();
	expect((await group?.readFrame())?.timestamp?.as(Time.Timescale.MILLI)).toBe(1_000);
	expect((await group?.readFrame())?.timestamp?.as(Time.Timescale.MILLI)).toBe(2_000);
});

test("a scale-less state reads back with its group's key", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const producer = new Producer<Value>({ track, deltas: true });
	producer.update({ a: 1, b: "x".repeat(64) }, Time.Timestamp.unscaled(7n));
	producer.update({ a: 2, b: "x".repeat(64) }, Time.Timestamp.unscaled(8n));
	producer.finish();

	const consumer = new Consumer<Value>({ track });
	const at = Time.Timestamp.unscaled(7n);
	expect(await consumer.next()).toEqual({ value: { a: 1, b: "x".repeat(64) }, at });
	expect(await consumer.next()).toEqual({ value: { a: 2, b: "x".repeat(64) }, at });
});

// Each state carries the timestamp of the frame that produced it, snapshot or delta, so a caller can
// hold it back until a playhead reaches it. `latest()` reports the head's own frame.
test("each state reads back with its frame's timestamp", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MILLI, compression: "deflate" });
	const producer = new Producer<Value>({ track, deltas: true });
	for (let n = 1; n <= 3; n++) {
		producer.update({ n, b: "x".repeat(64) }, Time.Timestamp.fromMillis(n * 1_000));
	}
	producer.finish();

	const consumer = new Consumer<Value>({ track });
	const states: [unknown, number | undefined][] = [];
	for await (const { value, at } of consumer) states.push([value.n, at?.as(Time.Timescale.MILLI)]);
	expect(states).toEqual([
		[1, 1_000],
		[2, 2_000],
		[3, 3_000],
	]);

	const latest = new Consumer<Value>({ track });
	const head = await latest.latest();
	expect(head?.value.n).toBe(3);
	expect(head?.at?.as(Time.Timescale.MILLI)).toBe(3_000);
});

test("a finished producer publishes nothing", () => {
	const producer = new Producer<Value>({ track: new Track.Producer("test", { maxAge: null }) });
	producer.update({ a: 1 }, key());
	producer.finish();
	expect(() => producer.update({ a: 2 }, key())).toThrow();
});

test("closing a producer ends readers short, and a later finish changes nothing", async () => {
	const track = new Track.Producer("test", { maxAge: null });
	const consumer = new Consumer<Value>({ track });
	const producer = new Producer<Value>({ track });
	producer.update({ n: 0 }, key());
	expect((await consumer.next())?.value).toEqual({ n: 0 });

	producer.close();
	producer.finish();
	await expect(consumer.next()).rejects.toBeInstanceOf(NetError.Dropped);
});
