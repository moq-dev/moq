import { describe, expect, onTestFinished, test } from "bun:test";
import { Duration, Instant, sleep, yieldNow } from "@moq/clock";
import { hostTime, Manual } from "@moq/clock/test";
import * as cache from "./cache.ts";
import { defined } from "./defined.test-util.ts";
import { Skipped, StreamCode } from "./error.ts";
import { dropHole, hooks, staleHole } from "./internal.ts";
import { superseding, withMax } from "./subscription.test-util.ts";
import { Timestamp } from "./time.ts";
import { Producer as TrackProducer } from "./track.ts";

// Run `fn` on a manual clock, stepped in milliseconds.
async function withClock(fn: (clock: { advance: (ms: number) => Promise<void> }) => Promise<void> | void) {
	const clock = new Manual();
	const installed = clock.install();
	try {
		await fn({ advance: (ms) => clock.advance(Duration.millis(ms)) });
	} finally {
		installed.close();
	}
}

// A track caching into `pool`, as a broadcast's tracks do.
function pooled(pool: cache.Pool, name = "test"): TrackProducer {
	const producer = new TrackProducer(name, { maxAge: null });
	hooks.poolTrack(producer, pool);
	return producer;
}

function finished(producer: TrackProducer, size: number): bigint {
	const group = hooks.appendNext(producer);
	group.writeFrame({ payload: new Uint8Array(size), timestamp: Timestamp.unscaled(group.start) });
	group.finish();
	return group.start;
}

// The sequences a fresh subscriber is handed: what the track still caches. Its mirrors are
// released once its close settles.
async function cached(producer: TrackProducer): Promise<bigint[]> {
	const subscriber = producer.subscribe(withMax({ delay: { max: null } }));
	const keys: bigint[] = [];
	for (let group = subscriber.tryRecvGroup(); group; group = subscriber.tryRecvGroup()) keys.push(group.start);
	subscriber.close();
	await yieldNow();
	return keys;
}

// Taking a group is a cache access: a reader handed one just inside the window can still read
// it almost a window later. Mirrors Rust `delivery_restarts_the_expiry_clock`.
test("delivery restarts a group's idle window", async () => {
	await withClock(async (clock) => {
		const pool = new cache.Pool({ expiry: Duration.millis(10_000) });
		const producer = pooled(pool);
		const subscriber = producer.subscribe(withMax({ order: "ascending", delay: { max: null } }));
		finished(producer, 1); // seq 0
		finished(producer, 1); // seq 1 takes the live edge, so seq 0 can expire

		await clock.advance(9_000);
		const reading = subscriber.tryRecvGroup();
		expect(reading?.start).toBe(0n);
		// Far beyond the write, inside the delivery. The new group runs the expiry scan.
		await clock.advance(9_000);
		finished(producer, 1);
		expect((await reading?.readFrame())?.payload.length).toBe(1);
		subscriber.close();
	});
});

// The pool's sweep reclaims every track's idle groups with no write behind it, the live edges
// excepted. Mirrors Rust `pool_sweep_expires_without_a_write`.
test("the sweep expires idle groups across tracks without a write", async () => {
	await withClock(async (clock) => {
		const pool = new cache.Pool({ expiry: Duration.millis(1_000) });
		const tracks = [pooled(pool, "a"), pooled(pool, "b")];
		const stalled = tracks.map((track) => {
			const group = hooks.appendNext(track); // left open
			group.writeFrame({ payload: new Uint8Array(1), timestamp: Timestamp.unscaled(group.start) });
			finished(track, 1); // the live edge
			return group;
		});

		await clock.advance(1_000);
		for (const group of stalled) expect(group.closed.peek()).toBeUndefined();
		await clock.advance(1_000 + 500);
		for (const group of stalled) expect(group.closed.peek()).toMatchObject({ code: StreamCode.Evicted });
		for (const track of tracks) expect(await cached(track)).toEqual([1n]);
	});
});

// Every run a fresh reader of `producer` is told was given up: what the track still holds.
function dropsHeld(producer: TrackProducer, max: Duration | null = null): bigint[] {
	const reader = producer.subscribe(max === Duration.ZERO ? superseding() : withMax({ delay: { max } }));
	const held: bigint[] = [];
	for (let run = hooks.tryDrop(reader); run; run = hooks.tryDrop(reader)) held.push(run.start);
	reader.close();
	return held;
}

const old = () => ({ reason: "old" as const });

// A run given up longer than the pool's idle window ago is forgotten by the sweep, even on a
// track that caches nothing, and a run given up since stays. Mirrors Rust
// `the_sweep_forgets_runs_past_the_expiry_window`.
test("the sweep forgets runs past the idle window", async () => {
	await withClock(async (clock) => {
		const pool = new cache.Pool({ expiry: Duration.millis(1_000) });
		const producer = pooled(pool);
		hooks.receiveTrack(producer);
		// A local track keeps what it skipped above its newest group, which its end relies on.
		const local = pooled(pool, "local");
		hooks.skipTrackGroups(local, 5n, 10n);
		hooks.dropTrackGroups(producer, 0n, 1n, old());
		hooks.dropTrackGroups(producer, 2n, 3n, old());
		await clock.advance(500);
		hooks.dropTrackGroups(producer, 4n, 5n, old());

		// The sweep at 1.5 s forgets the first two, given up at 0 s.
		await clock.advance(1_000);
		expect(dropsHeld(producer)).toEqual([4n]);

		await clock.advance(1_000);
		expect(dropsHeld(producer)).toEqual([]);
		expect(dropsHeld(local)).toEqual([5n]);
	});
});

const historyFrame = (key: bigint) => ({ timestamp: Timestamp.unscaled(key), payload: new Uint8Array(1) });

function historyReader(producer: TrackProducer, key: bigint) {
	return producer.subscribe(withMax({ ranges: [{ start: key, end: key }], delay: { max: null } })).ordered();
}

test("publisher skip boundary restores ancient groups and answers at capacity", async () => {
	await withClock(async (clock) => {
		const pool = new cache.Pool({ expiry: Duration.secs(1) });
		const producer = pooled(pool);
		using requests = producer.requests();
		for (let key = 0n; key <= 6146n; key += 2n) producer.appendGroup(historyFrame(key)).finish();
		await clock.advance(3000);
		pool.sweep();
		const groupReader = historyReader(producer, 0n);
		expect(groupReader.tryNextItem()).toBeUndefined();
		const fill = await requests.requestedFill();
		const group = fill?.accept(0n);
		expect(group).toBeDefined();
		group?.writeFrame(historyFrame(0n));
		group?.finish();
		fill?.close();
		groupReader.close();
		requests.createGroup(historyFrame(2n)).finish();
		for (let key = 6148n; key <= 8194n; key += 2n) producer.appendGroup(historyFrame(key)).finish();
		const reader = historyReader(producer, 1n);
		expect(reader.tryNextItem()).toBeUndefined();
		const skip = await requests.requestedFill();
		requests.skipGroups(1n, 2n);
		skip?.close();
		expect(reader.tryNextSkip()).toEqual({ start: 1n, end: 2n });
		reader.close();
		producer.close();
	});
});

test("publisher skip boundary keeps every answer of one fill at capacity", async () => {
	await withClock(async () => {
		const producer = pooled(new cache.Pool());
		using requests = producer.requests();
		requests.createGroup(historyFrame(5000n)).finish();
		for (let key = 5n; key <= 2051n; key += 2n) requests.skipGroups(key, key + 1n);
		requests.createGroup(historyFrame(4n)).finish();
		const reader = producer
			.subscribe(withMax({ ranges: [{ start: 0n, end: 4n }], delay: { max: null } }))
			.ordered();
		expect(reader.tryNextItem()).toBeUndefined();
		const fill = await requests.requestedFill();
		expect([fill?.start, fill?.end]).toEqual([0n, 4n]);
		requests.skipGroups(0n, 2n);
		const group = fill?.accept(2n);
		group?.writeFrame(historyFrame(2n));
		group?.finish();
		requests.skipGroups(3n, 4n);
		fill?.close();
		expect(reader.tryNextSkip()).toEqual({ start: 0n, end: 2n });
		expect(reader.tryNextSkip()).toEqual({ start: 3n, end: 4n });
		expect(reader.tryNextItem()?.kind).toBe("group");
		expect(reader.tryNextItem()?.kind).toBe("group");
		expect(await reader.nextItem()).toBeUndefined();
		reader.close();
		producer.close();
	});
});

// A fill's drop at capacity spares the skips it answered earlier until its reader takes them,
// so the reader never asks for the dropped group again. Mirrors the Rust
// `publisher_skip_boundary_keeps_a_fill_drop_and_its_earlier_skips`.
test("publisher skip boundary keeps a fill's drop and its earlier skips at capacity", async () => {
	await withClock(async () => {
		const producer = pooled(new cache.Pool());
		using requests = producer.requests();
		requests.createGroup(historyFrame(5000n)).finish();
		for (let key = 5n; key <= 2051n; key += 2n) requests.skipGroups(key, key + 1n);
		requests.createGroup(historyFrame(4n)).finish();
		const reader = producer
			.subscribe(withMax({ ranges: [{ start: 0n, end: 4n }], delay: { max: null } }))
			.ordered();
		expect(reader.tryNextItem()).toBeUndefined();
		const fill = await requests.requestedFill();
		expect([fill?.start, fill?.end]).toEqual([0n, 4n]);
		requests.skipGroups(0n, 2n);
		const group = fill?.accept(2n);
		group?.writeFrame(historyFrame(2n));
		group?.finish();
		fill?.dropGroups(3n, 4n);
		fill?.close();
		expect(reader.tryNextSkip()).toEqual({ start: 0n, end: 2n });
		expect(reader.tryNextItem()?.group?.start).toBe(2n);
		expect(reader.tryNextItem()).toMatchObject({ kind: "gap", start: 3n, end: 4n });
		expect(reader.tryNextItem()?.group?.start).toBe(4n);
		reader.close();
		producer.close();
	});
});

// A drop the publisher later calls a skip is a fresh skip, even below its last append, so the
// window keeps refusing it through Max Age. Mirrors the Rust
// `publisher_skip_boundary_protects_a_drop_corrected_to_a_skip`.
test("publisher skip boundary protects a drop corrected to a skip", async () => {
	await withClock(async (clock) => {
		const pool = new cache.Pool({ expiry: Duration.secs(1) });
		const producer = new TrackProducer("test", { maxAge: Duration.secs(3600) });
		hooks.poolTrack(producer, pool);
		using requests = producer.requests();
		requests.dropGroups(0n, 1n);
		producer.appendGroup(historyFrame(1n)).finish();
		requests.skipGroups(0n, 1n);
		for (let key = 3n; key <= 2051n; key += 2n) producer.appendGroup(historyFrame(key)).finish();
		await clock.advance(3000);
		pool.sweep();
		expect(() => requests.createGroup(historyFrame(0n))).toThrow(Skipped);
		producer.close();
	});
});

// Once the last handler leaves, the skips the read window retired for it go back to readers,
// whether they retired before or after it left. Mirrors the Rust
// `publisher_skip_boundary_restores_retired_skips_when_the_handler_leaves`.
for (const releaseFirst of [false, true]) {
	test(`publisher skip boundary restores retired skips when the handler leaves (release first: ${releaseFirst})`, async () => {
		await withClock(async (clock) => {
			const pool = new cache.Pool({ expiry: Duration.secs(1) });
			const producer = pooled(pool);
			const requests = producer.requests();
			producer.appendGroup(historyFrame(4n)).finish();
			if (releaseFirst) requests.close();
			await clock.advance(3000);
			pool.sweep();
			const skipped = () => {
				const reader = producer.subscribe(withMax({ delay: { max: null } }));
				const result = reader.isSkipped(0n, 4n);
				reader.close();
				return result;
			};
			if (!releaseFirst) {
				expect(skipped()).toBe(false);
				requests.close();
			}
			expect(skipped()).toBe(true);
			producer.close();
		});
	});
}

// A closed track without a handler keeps every skip, dated or not, as Rust does, and still
// releases its pool account.
test("publisher skip boundary keeps a closed live-only track's skips", async () => {
	await withClock(async (clock) => {
		let registered = false;
		const pool = new (class extends cache.Pool {
			override register(track: cache.Track<cache.Entry>): void {
				super.register(track);
				registered = true;
			}
			override unregister(track: cache.Track<cache.Entry>): void {
				super.unregister(track);
				registered = false;
			}
		})({ expiry: Duration.secs(1) });
		const producer = pooled(pool);
		for (const key of [0n, 2n, 4n]) producer.appendGroup(historyFrame(key)).finish();
		await clock.advance(3000);
		pool.sweep();
		for (const key of [6n, 8n]) producer.appendGroup(historyFrame(key)).finish();
		producer.close();
		await clock.advance(3000);
		pool.sweep();
		expect(registered).toBe(false);
		const reader = producer.subscribe(withMax({ delay: { max: null } }));
		for (const key of [1n, 3n, 5n, 7n]) expect(reader.isSkipped(key, key + 1n)).toBe(true);
		reader.close();
	});
});

test("publisher skip boundary protects a newly retracted group at capacity", async () => {
	await withClock(() => {
		const producer = new TrackProducer("test", { maxAge: Duration.secs(3600) });
		for (let key = 0n; key <= 2048n; key += 2n) producer.appendGroup(historyFrame(key)).finish();
		producer.appendGroup(historyFrame(2049n)).skip();
		const reader = producer.subscribe(withMax({ delay: { max: null } }));
		expect(reader.isSkipped(2049n, 2050n)).toBe(true);
		reader.close();
		producer.close();
	});
});

test("publisher skip boundary releases a closed track after idle expiry", async () => {
	await withClock(async (clock) => {
		let registered = false;
		const pool = new (class extends cache.Pool {
			override register(track: cache.Track<cache.Entry>): void {
				super.register(track);
				registered = true;
			}
			override unregister(track: cache.Track<cache.Entry>): void {
				super.unregister(track);
				registered = false;
			}
		})({ expiry: Duration.secs(1) });
		const producer = new TrackProducer("test", { maxAge: Duration.secs(3600) });
		hooks.poolTrack(producer, pool);
		producer.appendGroup(historyFrame(4n)).finish();
		expect(registered).toBe(true);
		producer.close();
		await clock.advance(3000);
		pool.sweep();
		expect(registered).toBe(false);
	});
});

test("publisher skip boundary prunes coalesced deadlines while idle", async () => {
	await withClock(async (clock) => {
		const pool = new cache.Pool({ expiry: Duration.secs(10) });
		const producer = new TrackProducer("test", { maxAge: Duration.millis(640) });
		hooks.poolTrack(producer, pool);
		using requests = producer.requests();
		for (let key = 0n; key < 2048n; key++) {
			requests.skipGroups(key, key + 1n);
			await clock.advance(1);
		}
		expect(hooks.skipHistory(producer).fresh).toBeLessThanOrEqual(65);
		await clock.advance(1280);
		pool.sweep();
		expect(hooks.skipHistory(producer).fresh).toBe(0);
		expect(dropsHeld(producer)).toEqual([0n]);
		producer.close();
	});
});

test("publisher skip boundary trims around a fresh first skip and a coalesced tail", async () => {
	await withClock(async (clock) => {
		const pool = new cache.Pool({ expiry: Duration.secs(10) });
		const producer = new TrackProducer("test", { maxAge: Duration.secs(1) });
		hooks.poolTrack(producer, pool);
		using requests = producer.requests();
		requests.createGroup(historyFrame(5000n)).finish();
		for (let key = 10n; key <= 2070n; key += 2n) requests.skipGroups(key, key + 1n);
		await clock.advance(500);
		requests.skipGroups(1n, 2n);
		requests.skipGroups(11n, 12n);
		await clock.advance(500);
		pool.sweep();
		const reader = producer.subscribe(withMax({ delay: { max: null } }));
		expect(reader.isSkipped(1n, 2n)).toBe(true);
		expect(reader.isSkipped(10n, 11n)).toBe(false);
		expect(reader.isSkipped(11n, 12n)).toBe(true);
		expect(reader.isSkipped(12n, 13n)).toBe(false);
		reader.close();
		producer.close();
	});
});

test("publisher skip boundary bounds archive replay starting above zero", async () => {
	await withClock(async (clock) => {
		const pool = new cache.Pool({ expiry: Duration.secs(1) });
		const producer = pooled(pool);
		using requests = producer.requests();
		for (let key = 101n; key <= 4201n; key += 2n) {
			requests.skipGroups(key - 1n, key);
			requests.createGroup(historyFrame(key)).finish();
		}
		await clock.advance(3000);
		pool.sweep();
		expect(hooks.skipHistory(producer).retired).toBe(1024);
		requests.createGroup(historyFrame(10n)).finish();
		requests.createGroup(historyFrame(101n)).finish();
		expect(() => requests.createGroup(historyFrame(4200n))).toThrow(Skipped);
		producer.close();
	});
});

test("publisher skip boundary transfers the original deadline on a partial restore", async () => {
	await withClock(async (clock) => {
		const pool = new cache.Pool({ expiry: Duration.secs(1) });
		const producer = new TrackProducer("test", { maxAge: Duration.secs(8) });
		hooks.poolTrack(producer, pool);
		using requests = producer.requests();
		producer.appendGroup(historyFrame(4n)).finish();
		await clock.advance(4000);
		pool.sweep();
		expect(hooks.skipHistory(producer)).toEqual({ fresh: 1, retired: 1 });
		requests.skipGroups(1n, 2n);
		expect(hooks.skipHistory(producer)).toEqual({ fresh: 3, retired: 2 });
		await clock.advance(4000);
		pool.sweep();
		expect(hooks.skipHistory(producer)).toEqual({ fresh: 0, retired: 1 });
		expect(() => requests.createGroup(historyFrame(1n))).toThrow(Skipped);
		producer.close();
	});
});

test("publisher skip boundary does not revive a retired group span on eviction", async () => {
	await withClock(async (clock) => {
		const pool = new cache.Pool({ expiry: Duration.secs(2) });
		const producer = new TrackProducer("test", { maxAge: Duration.secs(1) });
		hooks.poolTrack(producer, pool);
		using requests = producer.requests();
		requests.createGroup(historyFrame(0n)).finishAt(4n);
		requests.createGroup(historyFrame(5000n)).finish();
		requests.skipGroups(1n, 2n);
		for (let key = 10n; key <= 2056n; key += 2n) requests.skipGroups(key, key + 1n);
		await clock.advance(1100);
		pool.sweep();
		const reader = producer.subscribe(withMax({ delay: { max: null } }));
		expect(reader.isSkipped(1n, 2n)).toBe(false);
		await clock.advance(1000);
		pool.sweep();
		expect(reader.isSkipped(1n, 2n)).toBe(false);
		expect(hooks.skipHistory(producer).fresh).toBe(0);
		expect(() => requests.createGroup(historyFrame(1n))).toThrow(Skipped);
		reader.close();
		producer.close();
	});
});

test("publisher skip boundary settles a retired skip inside a lost span", async () => {
	await withClock(async (clock) => {
		const pool = new cache.Pool({ expiry: Duration.secs(1) });
		const producer = pooled(pool);
		const requests = producer.requests();
		requests.createGroup(historyFrame(10n)).finish();
		requests.skipGroups(5n, 6n);
		for (const key of [3n, 7n]) {
			const reader = historyReader(producer, key);
			expect(reader.tryNextItem()).toBeUndefined();
			const fill = await requests.requestedFill();
			fill?.dropGroups(key, key + 1n);
			fill?.close();
			reader.close();
		}
		await clock.advance(3000);
		pool.sweep();
		requests.close();
		const reader = producer.subscribe(withMax({ delay: { max: null } }));
		expect(reader.isSkipped(5n, 6n)).toBe(true);
		expect(reader.isSkipped(4n, 5n)).toBe(true);
		expect(reader.isSkipped(6n, 7n)).toBe(true);
		reader.close();
		producer.close();
	});
});

test("publisher skip boundary survives expiry while a handler owes lower keys", async () => {
	await withClock(async (clock) => {
		const pool = new cache.Pool({ expiry: Duration.millis(1000) });
		const producer = pooled(pool);
		const requests = producer.requests();
		const frame = (key: bigint) => ({ timestamp: Timestamp.unscaled(key), payload: new Uint8Array(1) });
		requests.createGroup(frame(30n)).finish();
		requests.skipGroups(20n, 21n);
		await clock.advance(3000);
		pool.sweep();

		const reader = producer
			.subscribe(withMax({ ranges: [{ start: 20n, end: 20n }], delay: { max: null } }))
			.ordered();
		expect(reader.tryNextItem()).toBeUndefined();
		const fill = await requests.requestedFill();
		expect([fill?.start, fill?.end]).toEqual([20n, 21n]);
		expect(() => requests.createGroup(frame(20n))).toThrow(Skipped);
		requests.createGroup(frame(10n)).finish();
		requests.skipGroups(20n, 21n);
		fill?.close();
		expect(reader.tryNextSkip()).toEqual({ start: 20n, end: 21n });
		expect(await reader.nextItem()).toBeUndefined();
		reader.close();
		requests.close();
		producer.close();
	});
});

test("publisher skip boundary protects fresh skips beyond the unbounded history cap", async () => {
	await withClock(async (clock) => {
		const pool = new cache.Pool({ expiry: Duration.millis(1000) });
		const producer = new TrackProducer("test", { maxAge: Duration.secs(3600) });
		hooks.poolTrack(producer, pool);
		for (let key = 0n; key <= 2050n; key += 2n)
			producer.appendGroup({ timestamp: Timestamp.unscaled(key), payload: new Uint8Array(1) }).finish();
		await clock.advance(3000);
		pool.sweep();
		const reader = producer.subscribe(withMax({ delay: { max: null } }));
		expect(reader.isSkipped(1n, 2n)).toBe(true);
		reader.close();
		producer.close();
	});
});

test("publisher skip boundary preserves fresh writes after idle expiry", async () => {
	await withClock(async (clock) => {
		const pool = new cache.Pool({ expiry: Duration.millis(1000) });
		const producer = new TrackProducer("test", { maxAge: Duration.secs(3600) });
		hooks.poolTrack(producer, pool);
		const requests = producer.requests();
		const frame = (key: bigint) => ({ timestamp: Timestamp.unscaled(key), payload: new Uint8Array(1) });
		for (let key = 0n; key <= 2050n; key += 2n) producer.appendGroup(frame(key)).finish();
		for (let i = 0; i < 2; i++) {
			await clock.advance(3000);
			pool.sweep();
		}
		const reader = producer.subscribe(withMax({ delay: { max: null } }));
		expect(reader.isSkipped(1n, 2n)).toBe(false);
		requests.createGroup(frame(0n)).finish();
		expect(() => requests.createGroup(frame(1n))).toThrow(Skipped);
		reader.close();
		requests.close();
		producer.close();
	});
});

test("publisher skip boundary keeps drops writable and refuses skipped fills", async () => {
	await withClock(async (clock) => {
		const pool = new cache.Pool({ expiry: Duration.millis(1000) });
		const producer = pooled(pool);
		const requests = producer.requests();
		const frame = (key: bigint) => ({ timestamp: Timestamp.unscaled(key), payload: new Uint8Array(1) });
		requests.dropGroups(0n, 1n);
		producer.appendGroup(frame(3n)).finish();
		await clock.advance(3000);
		pool.sweep();
		requests.createGroup(frame(0n)).finish();
		const reader = producer
			.subscribe(withMax({ ranges: [{ start: 1n, end: 1n }], delay: { max: null } }))
			.ordered();
		expect(reader.tryNextItem()).toBeUndefined();
		const fill = await requests.requestedFill();
		expect(() => fill?.accept(1n)).toThrow(Skipped);
		fill?.close();
		reader.close();
		requests.close();
		producer.close();
	});
});

test("an expired local drop stays missing while the next group is the live edge", async () => {
	await withClock(async (clock) => {
		const pool = new cache.Pool({ expiry: Duration.millis(1000) });
		const producer = pooled(pool);
		const requests = producer.requests();
		requests.dropGroups(0n, 1n);
		producer.appendGroup({ timestamp: Timestamp.unscaled(1n), payload: new Uint8Array(1) }).finish();
		requests.close();
		await clock.advance(3000);
		pool.sweep();
		const reader = producer.subscribe(withMax({ ranges: [{ start: 0n }], delay: { max: null } })).ordered();
		expect(reader.tryNextItem()).toMatchObject({ kind: "gap", start: 0n, end: 1n });
		reader.close();
		producer.close();
	});
});

test("publisher skip boundary retires in key order regardless of cached groups", async () => {
	await withClock(async (clock) => {
		const pool = new cache.Pool({ expiry: Duration.millis(1000) });
		const producer = pooled(pool);
		const frame = (key: bigint) => ({ timestamp: Timestamp.unscaled(key), payload: new Uint8Array(1) });
		// One more than the 1024-run window, with every group still cached.
		for (let key = 0n; key <= 2050n; key += 2n) producer.appendGroup(frame(key)).finish();
		const check = () => {
			const reader = producer.subscribe(withMax({ delay: { max: null } }));
			expect(reader.isSkipped(1n, 2n)).toBe(false);
			expect(reader.isSkipped(3n, 4n)).toBe(true);
			reader.close();
		};
		check();
		producer.appendGroup(frame(2051n)).finish();
		await clock.advance(3000);
		pool.sweep();
		check();
		const requests = producer.requests();
		requests.createGroup(frame(0n)).finish();
		expect(() => requests.createGroup(frame(1n))).toThrow(Skipped);

		// A handler answering the oldest miss must reach its reader even at the cap.
		const reader = producer
			.subscribe(withMax({ ranges: [{ start: 1n, end: 1n }], delay: { max: null } }))
			.ordered();
		expect(reader.tryNextItem()).toBeUndefined();
		const fill = await requests.requestedFill();
		expect([fill?.start, fill?.end]).toEqual([1n, 2n]);
		requests.skipGroups(1n, 2n);
		fill?.close();
		expect(reader.tryNextSkip()).toEqual({ start: 1n, end: 2n });
		reader.close();
		requests.close();
		producer.close();
	});
});

// A history-backed skip kept above the track's edge is dated once the edge passes it, so an expiry
// scan past its window forgets it with no other drop to rearm it. A closed track with no handler
// keeps its skip for late readers, as a live-only one does. Mirrors Rust
// `a_kept_local_skip_expires_once_the_edge_passes_it`.
test("a kept local skip expires once the edge passes it, but not once a live-only track closes", async () => {
	await withClock(async (clock) => {
		const pool = new cache.Pool({ expiry: Duration.millis(1_000) });
		const passed = pooled(pool);
		const closed = pooled(pool, "closed");
		using _requests = passed.requests();
		hooks.skipTrackGroups(passed, 0n, 10n);
		hooks.skipTrackGroups(closed, 0n, 10n);
		await clock.advance(3_000);
		expect(dropsHeld(passed)).toEqual([0n]);
		expect(dropsHeld(closed)).toEqual([0n]);

		// The write's own expiry scan finds the skip.
		hooks.createEmpty(passed, 10n).finish();
		expect(dropsHeld(passed)).toEqual([]);

		closed.close();
		await clock.advance(1_500);
		expect(dropsHeld(closed)).toEqual([0n]);
	});
});

// A final drop ends a group still arriving, but leaves one that finished here to every reader, as a
// group arriving after its drop replaces it. Mirrors Rust `a_final_drop_leaves_a_finished_group`.
test("a final drop leaves a finished group", async () => {
	onTestFinished(new Manual().install().close);
	const producer = pooled(new cache.Pool());
	hooks.receiveTrack(producer);
	hooks.createEmpty(producer, 0n).finish();
	const open = hooks.createEmpty(producer, 1n);
	hooks.dropTrackGroups(producer, 0n, 2n, { reason: "drop" });

	expect(dropsHeld(producer)).toEqual([1n]);
	expect(open.closed.peek()).toBeInstanceOf(Error);
	expect(await cached(producer)).toContain(0n);
});

// A reader that judged a dropped run before the pool forgot it keeps that verdict as its own, so it
// asks no fill for the run once the track forgets it; only a reader that never judged it finds it
// unknown and asks. Mirrors Rust `a_forgotten_run_is_asked_only_by_a_reader_that_never_judged_it`.
test("a forgotten run is asked only by a reader that never judged it", async () => {
	await withClock(async (clock) => {
		const pool = new cache.Pool({ expiry: Duration.millis(10_000) });
		const producer = pooled(pool);
		hooks.receiveTrack(producer);
		const requests = producer.requests();
		const patient = () =>
			producer.subscribe(
				withMax({ order: "ascending", ranges: [{ start: 0n }], delay: { max: Duration.secs(3600) } }),
			);
		const asked = async () => {
			const runs: bigint[][] = [];
			for (;;) {
				const fill = await Promise.race([requests.requestedFill(), yieldNow().then(() => undefined)]);
				if (!fill) return runs;
				runs.push([fill.start, fill.end]);
			}
		};
		const reader = patient();
		hooks.createEmpty(producer, 0n).finish();
		hooks.dropTrackGroups(producer, 1n, 2n, { reason: "old" });
		hooks.createEmpty(producer, 2n).finish();
		expect((await reader.recvGroup())?.start).toBe(0n);
		expect((await reader.recvGroup())?.start).toBe(2n);
		// Waiting for more, the reader judges what it misses: the drop settles it.
		const next = reader.recvGroup();
		expect(await asked()).toEqual([]);

		await clock.advance(40_000);
		pool.sweep();
		expect(dropsHeld(producer)).toEqual([]);
		expect(await asked()).toEqual([]);

		// With group 0, which expired too, once it waits past the group still cached.
		const later = patient();
		expect((await later.recvGroup())?.start).toBe(2n);
		const first = later.recvGroup();
		expect(await asked()).toEqual([[0n, 2n]]);

		for (const sub of [reader, later]) sub.close();
		requests.close();
		await Promise.allSettled([next, first]);
	});
});

// A copy whose wire names every start forgets the skip below where its feed starts once the pool's
// expiry window passes. A reader from the oldest group then asks a fill for the keys under the
// start, and the upstream's answer settles them: the live feed never delivers there. JS asks the
// evicted group as its own fill, where Rust asks one fill for both. Mirrors Rust
// `a_forgotten_skip_below_the_start_settles_on_the_fill_answer`.
test("a forgotten skip below the start settles on the fill answer", async () => {
	await withClock(async (clock) => {
		const pool = new cache.Pool({ expiry: Duration.millis(10_000) });
		const producer = pooled(pool);
		hooks.receiveTrack(producer);
		hooks.proveTrack(producer);
		hooks.startTrack(producer, { start: 2n, resolved: true });
		const requests = producer.requests();
		hooks.skipTrackGroups(producer, 0n, 2n);
		hooks.createEmpty(producer, 2n).finish();
		await clock.advance(40_000);
		hooks.createEmpty(producer, 3n).finish();
		pool.sweep();
		expect(dropsHeld(producer)).toEqual([]);

		const later = producer
			.subscribe(withMax({ order: "ascending", ranges: [{ start: 0n }], delay: { max: Duration.secs(3600) } }))
			.ordered();
		expect(later.tryNextItem()).toBeUndefined();
		const first = await requests.requestedFill();
		// It asks the keys under the start, then the evicted group, and upstream holds neither.
		const fills: string[] = [];
		const items: string[] = [];
		for (
			let fill = first;
			fill;
			fill = await Promise.race([requests.requestedFill(), yieldNow().then(() => undefined)])
		) {
			fills.push(`${fill.start}..${fill.end}`);
			fill.dropGroups(fill.start, fill.end);
			await yieldNow();
			for (let item = later.tryNextItem(); item; item = later.tryNextItem())
				items.push(item.kind === "gap" ? `gap ${item.start}..${item.end}` : `group ${item.group.start}`);
		}
		expect(fills).toEqual(["0..2", "2..3"]);
		expect(items).toEqual(["gap 0..2", "gap 2..3", "group 3"]);

		later.close();
		requests.close();
	});
});

// A forgotten skip under the start with unaccounted keys below it still settles a reader starting
// inside it on the fill's answer: the copy accounts the skip's own keys, so the live feed owes none
// of them. JS asks the evicted group as its own fill, as above.
test("a forgotten skip above unaccounted keys settles on the fill answer", async () => {
	await withClock(async (clock) => {
		const pool = new cache.Pool({ expiry: Duration.millis(10_000) });
		const producer = pooled(pool);
		hooks.receiveTrack(producer);
		hooks.proveTrack(producer);
		hooks.startTrack(producer, { start: 10n, resolved: true });
		const requests = producer.requests();
		hooks.skipTrackGroups(producer, 8n, 10n);
		hooks.createEmpty(producer, 10n).finish();
		await clock.advance(40_000);
		hooks.createEmpty(producer, 11n).finish();
		pool.sweep();
		expect(dropsHeld(producer)).toEqual([]);

		const later = producer
			.subscribe(withMax({ order: "ascending", ranges: [{}], delay: { max: Duration.secs(3600) } }))
			.ordered()
			.withRange({ start: { included: 8n } });
		expect(later.tryNextItem()).toBeUndefined();
		const first = await Promise.race([requests.requestedFill(), clock.advance(1_000).then(() => undefined)]);
		// It asks the skip's keys, then the evicted group, never a key below the skip.
		const fills: string[] = [];
		const items: string[] = [];
		for (
			let fill = first;
			fill;
			fill = await Promise.race([requests.requestedFill(), yieldNow().then(() => undefined)])
		) {
			fills.push(`${fill.start}..${fill.end}`);
			fill.dropGroups(fill.start, fill.end);
			await yieldNow();
			for (let item = later.tryNextItem(); item; item = later.tryNextItem())
				items.push(item.kind === "gap" ? `gap ${item.start}..${item.end}` : `group ${item.group.start}`);
		}
		expect(fills).toEqual(["8..10", "10..11"]);
		expect(items).toEqual(["gap 8..10", "gap 10..11", "group 11"]);

		later.close();
		requests.close();
	});
});

// A forgotten skip under the start stays accounted once the feed's start moves below it: the
// publisher reported it already and does not report it again, so a reader from below the old start
// asks a fill for its keys rather than wait on the live feed for good.
test("a forgotten skip under a start moved below it settles on the fill answer", async () => {
	await withClock(async (clock) => {
		const pool = new cache.Pool({ expiry: Duration.millis(10_000) });
		const producer = pooled(pool);
		hooks.receiveTrack(producer);
		hooks.proveTrack(producer);
		hooks.startTrack(producer, { start: 10n, resolved: true });
		const requests = producer.requests();
		hooks.skipTrackGroups(producer, 8n, 11n);
		hooks.createEmpty(producer, 11n).finish();
		await clock.advance(40_000);
		hooks.createEmpty(producer, 12n).finish();
		pool.sweep();
		expect(dropsHeld(producer)).toEqual([]);
		hooks.startTrack(producer, { start: 7n, resolved: true });

		const later = producer
			.subscribe(withMax({ order: "ascending", ranges: [{ start: 7n }], delay: { max: Duration.secs(3600) } }))
			.ordered();
		hooks.createEmpty(producer, 7n).finish();
		const fills: string[] = [];
		const items: string[] = [];
		const read = () => {
			for (let item = later.tryNextItem(); item; item = later.tryNextItem())
				items.push(item.kind === "gap" ? `gap ${item.start}..${item.end}` : `group ${item.group.start}`);
		};
		read();
		for (
			let fill = await Promise.race([requests.requestedFill(), clock.advance(1_000).then(() => undefined)]);
			fill;
			fill = await Promise.race([requests.requestedFill(), yieldNow().then(() => undefined)])
		) {
			fills.push(`${fill.start}..${fill.end}`);
			fill.dropGroups(fill.start, fill.end);
			await yieldNow();
			read();
		}
		// JS asks the evicted group as its own fill, where Rust asks one fill for both.
		expect(fills).toEqual(["8..11", "11..12"]);
		expect(items).toEqual(["group 7", "gap 8..11", "gap 11..12", "group 12"]);

		later.close();
		requests.close();
	});
});

test("only a whole fill clears an unscoped drop", async () => {
	await withClock(async () => {
		for (const hole of [dropHole(), { reason: "old" } as const]) {
			const producer = new TrackProducer("test", { maxAge: null });
			hooks.dropTrackGroups(producer, 0n, 1n, hole);
			hooks.receiveGroup(producer, { start: 0n, offset: 1, fill: Number.POSITIVE_INFINITY }).finish();
			expect(dropsHeld(producer)).toEqual([0n]);
			hooks.receiveGroup(producer, { start: 0n, offset: 0, fill: Number.POSITIVE_INFINITY }).finish();
			expect(dropsHeld(producer)).toEqual([]);
			expect(await cached(producer)).toEqual([0n]);
			producer.close();
		}
	});
});

// A fill answers the wide reader. The live feed already accounted for the key with OLD,
// first in its drop record and then, once the pool forgets that record, in its arrivals.
for (const [when, elapsed] of [
	["before", 1_100],
	["after", 1_500],
] as const) {
	test(`an evicted fill is asked again ${when} the feed's stale drop expires`, async () => {
		await withClock(async (clock) => {
			const pool = new cache.Pool({ expiry: Duration.millis(1_000) });
			const producer = pooled(pool);
			hooks.receiveTrack(producer);
			hooks.proveTrack(producer);
			hooks.startTrack(producer, { start: 0n, resolved: true });
			const requests = producer.requests();
			const narrow = hooks.serves(producer.subscribe(superseding()));
			hooks.dropTrackGroups(producer, 0n, 1n, staleHole(0));
			hooks.createEmpty(producer, 1n).finish();
			expect(hooks.tryDrop(narrow)).toMatchObject({ start: 0n, end: 1n, reason: "old" });
			expect(narrow.tryRecvGroup()?.start).toBe(1n);

			const read = async () => {
				const wide = producer.subscribe({ ranges: [{ start: 0n }] });
				expect(wide.tryRecvGroup()?.start).toBe(1n);
				expect(wide.tryRecvGroup()).toBeUndefined();
				expect(hooks.fillsOwe(producer, 0n, 1n)).toEqual([{ start: 0n, end: 1n }]);
				const fill = defined(await requests.requestedFill());
				defined(fill.accept(0n)).finish();
				fill.close();
				expect(wide.tryRecvGroup()?.start).toBe(0n);
				expect(hooks.tryRecvGroup(narrow, true)).toEqual({ kind: "idle" });
				wide.close();
			};
			await read();
			// A group expires after one idle window. Drops round up to the next quarter window.
			await clock.advance(elapsed);
			pool.sweep();
			expect(hooks.producerHoldsGroup(producer, 0n)).toBe(false);
			expect(dropsHeld(producer, Duration.ZERO)).toEqual(when === "before" ? [0n] : []);
			await read();
			narrow.close();
			requests.close();
			producer.close();
		});
	});
}

// A failed fill answer's drop accounts nothing the feed owes, even once the pool forgets it: the gap
// stays owed until the feed delivers it or the tail's grace passes, as Rust records no drop for it.
test("a forgotten failed fill answer leaves its gap owed", async () => {
	await withClock(async (clock) => {
		const pool = new cache.Pool({ expiry: Duration.millis(1_000) });
		const producer = pooled(pool);
		hooks.receiveTrack(producer);
		const reader = producer.subscribe(withMax({ delay: { max: Duration.millis(60_000) } }));
		for (const key of [0n, 2n]) hooks.receiveGroup(producer, { start: key, offset: 0 }).finish();
		hooks.abortGroup(
			hooks.receiveGroup(producer, { start: 1n, offset: 0, fill: Number.POSITIVE_INFINITY }),
			new Error("archive failed"),
		);
		hooks.endTrack(producer, { group: 3n, frame: 0 });
		await yieldNow();
		// A failed fill answer says nothing of the feed, so it records no drop, as in Rust.
		expect(dropsHeld(producer)).toEqual([]);
		expect(producer.closed.peek()).toBeUndefined();

		await clock.advance(3_000);
		expect(dropsHeld(producer)).toEqual([]);
		expect(producer.closed.peek()).toBeUndefined();
		reader.close();
	});
});

// A failed fill answer a reader still holds stays readable, and reclaimable by the pool: it leaves
// delivery, not the cache, as Rust keeps a spent fetch-only slot until its scan reclaims it.
test("a held failed fill answer stays readable", async () => {
	onTestFinished(new Manual().install().close);
	const pool = new cache.Pool({});
	const producer = pooled(pool);
	hooks.receiveTrack(producer);
	const reader = producer.subscribe({ ranges: [{}] });
	const answer = hooks.receiveGroup(producer, { start: 1n, offset: 0, fill: Number.POSITIVE_INFINITY });
	answer.writeFrame({ payload: new Uint8Array(10_000), timestamp: Timestamp.unscaled(answer.start) });
	const group = await reader.recvGroup();
	expect(group?.start).toBe(1n);
	hooks.abortGroup(answer, new Error("archive failed"));
	await yieldNow();
	expect((await group?.readFrame())?.payload.byteLength).toBe(10_000);
	reader.close();
});

// A received copy that reached its end through a drop stays ended once the pool forgets the drop,
// since the forgotten run stays accounted for. Mirrors Rust
// `a_reached_end_outlives_its_expired_drops`.
test("a reached end outlives its forgotten drop", async () => {
	await withClock(async (clock) => {
		const pool = new cache.Pool({ expiry: Duration.millis(1_000) });
		const producer = pooled(pool);
		hooks.receiveTrack(producer);
		hooks.createEmpty(producer, 0n).finish();
		hooks.dropTrackGroups(producer, 1n, 3n, { reason: "drop" });
		hooks.endTrack(producer, { group: 3n, frame: 0 });
		const done = (reader: ReturnType<TrackProducer["subscribe"]>) => {
			for (let recv = hooks.tryRecvGroup(reader, false); ; recv = hooks.tryRecvGroup(reader, false)) {
				if (recv.kind !== "group") return recv.kind;
				recv.group.close();
			}
		};
		const reader = producer.subscribe(withMax({ delay: { max: Duration.millis(60_000) } }));
		expect(done(reader)).toBe("done");

		await clock.advance(3_000);
		expect(dropsHeld(producer)).toEqual([]);
		expect(done(reader)).toBe("done");
		const late = producer.subscribe(withMax({ delay: { max: Duration.millis(60_000) } }));
		expect(done(late)).toBe("done");
		reader.close();
		late.close();
	});
});

test("the last track out of the pool stops its sweep", async () => {
	const clock = new Manual();
	onTestFinished(clock.install().close);
	const pool = new cache.Pool({ expiry: Duration.millis(1_000) });
	const open = () => {
		const track = new cache.Track(pool, {
			protects: () => false,
			evict: () => {},
			settle: () => {},
			shed: () => {},
			expireDrops: () => false,
			holdsDrops: () => false,
		});
		const entry = { charge: track.charge() };
		track.insert(entry);
		return () => track.remove(entry);
	};
	const later = sleep(Duration.millis(1_200));
	const [first, second] = [open(), open()];
	first();
	// The other track keeps the sweep, due every half window.
	expect(await clock.fire()).toEqual(Instant.ZERO.saturatingAdd(Duration.millis(500)));
	second();
	expect(await clock.fire()).toEqual(Instant.ZERO.saturatingAdd(Duration.millis(1_200)));
	await later;
});

// Each pair leaves a pool sweeping, then outlasts its sweep in a guarded test that installs no
// clock, which fails if the sweep still runs. See `cache.test-util.ts`.
describe("a sweep never outlives its test", () => {
	const leak = () => {
		const producer = pooled(new cache.Pool({ expiry: Duration.millis(100) }));
		finished(producer, 1); // may expire
		finished(producer, 1); // the live edge
	};

	const manual = new Manual();
	test("a pool on a Manual clock is left behind", () => {
		onTestFinished(manual.install().close);
		leak();
	});
	test("a later test outlasts its sweep", async () => {
		await manual.advance(Duration.secs(1));
	});

	// Unset when the later test is selected alone: no pool was left behind to outlast.
	let outlasted: Promise<void> | undefined;
	test("a pool on the host clock is left behind", () => {
		hostTime(); // the case under test
		leak();
		// Due after the sweep, so the host fires it second.
		outlasted = sleep(Duration.millis(100));
	});
	test("a later test outlasts its host sweep", async () => {
		await outlasted;
	});
});
