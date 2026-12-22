import { afterEach, beforeEach, expect, test } from "bun:test";
import { Duration, type Installed, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import * as Moq from "@moq/net";
import { defined } from "./defined.test-util.ts";
import { Consumer } from "./thumbnail.ts";

let clock: Installed;
beforeEach(() => {
	clock = new Manual().install();
});
afterEach(() => clock.close());

const bytes = (text: string) => new TextEncoder().encode(text);
// Lets every queued microtask and yield of a read run.
const settle = async () => {
	for (let i = 0; i < 20; i++) await yieldNow();
};
const frame = (text: string, key: bigint) => ({ payload: bytes(text), timestamp: Moq.Time.Timestamp.unscaled(key) });

test("reads the latest still, then each newer one", async () => {
	const broadcast = new Moq.Broadcast.Producer();
	const track = defined(broadcast.createTrack("thumbnail", {}));
	track.writeFrame(frame("old", 0n));
	track.writeFrame(frame("new", 1n));

	const consumer = new Consumer(broadcast.consume().track("thumbnail"));
	const still = await consumer.next();
	expect(still?.payload).toEqual(bytes("new"));
	expect(still?.timestamp).toEqual(Moq.Time.Timestamp.unscaled(1n));

	const next = consumer.next();
	track.writeFrame(frame("newer", 2n));
	expect((await next)?.payload).toEqual(bytes("newer"));

	track.finish();
	expect(await consumer.next()).toBeUndefined();
	consumer.close();
	broadcast.close();
});

test("waits for the first still, and a close ends the wait", async () => {
	const broadcast = new Moq.Broadcast.Producer();
	const track = defined(broadcast.createTrack("thumbnail", {}));
	const consumer = new Consumer(broadcast.consume().track("thumbnail"));
	const first = consumer.next();
	track.writeFrame(frame("first", 0n));
	expect((await first)?.payload).toEqual(bytes("first"));

	const pending = consumer.next();
	consumer.close();
	expect(await pending).toBeUndefined();
	broadcast.close();
});

test("the subscription is the publisher's only demand, and closing releases it", async () => {
	const broadcast = new Moq.Broadcast.Producer();
	const track = defined(broadcast.createTrack("thumbnail", {}));
	expect(track.demand().wanted.peek()).toBe(false);
	const consumer = new Consumer(broadcast.consume().track("thumbnail"));
	expect(track.demand().wanted.peek()).toBe(true);
	consumer.close();
	await Promise.resolve();
	expect(track.demand().wanted.peek()).toBe(false);
	broadcast.close();
});

test("a failed still is skipped for the next", async () => {
	const broadcast = new Moq.Broadcast.Producer();
	const track = defined(broadcast.createTrack("thumbnail", {}));
	const consumer = new Consumer(broadcast.consume().track("thumbnail"));

	// A still still arriving when it is given up, as one a newer sample supersedes mid-transfer.
	const partial = track.appendFrame({ size: 8, timestamp: Moq.Time.Timestamp.unscaled(0n) });
	partial.write(bytes("half"));
	const read = consumer.next();
	// Let the read reach the partial frame, so the abort fails it mid-read.
	await yieldNow();
	partial.abort();
	track.writeFrame(frame("whole", 1n));
	expect((await read)?.payload).toEqual(bytes("whole"));
	consumer.close();
	broadcast.close();
});

/** What one read of a track returns, as `rs/hang` also checks it; see its `Case`. */
interface Case {
	name: string;
	timescale: number | null;
	history: boolean;
	stills: number[];
	finished: boolean;
	range: { start: number; end: number | null } | null;
	read: number[] | null;
	ends: boolean;
}

const cases = (await Bun.file(
	new URL("../../../rs/hang/fixtures/thumbnail-read.json", import.meta.url),
).json()) as Case[];

test("the shared fixture has cases", () => {
	expect(cases.length).toBeGreaterThan(0);
});

for (const c of cases) {
	test(`shared read fixture: ${c.name}`, async () => {
		const { Timescale, Timestamp } = Moq.Time;
		const broadcast = new Moq.Broadcast.Producer();
		const timescale = c.timescale === null ? null : Timescale(c.timescale);
		const track = defined(
			broadcast.createTrack("thumbnail", { timescale, maxAge: c.history ? null : Duration.ZERO }),
		);
		for (const at of c.stills) {
			const timestamp = timescale === null ? Timestamp.unscaled(at) : new Timestamp(at, timescale);
			track.writeFrame({ payload: bytes(String(at)), timestamp });
		}
		if (c.finished) track.finish();

		const range = c.range
			? {
					start: Timestamp.fromMillis(c.range.start),
					end: c.range.end === null ? undefined : Timestamp.fromMillis(c.range.end),
				}
			: undefined;
		const consumer = new Consumer(broadcast.consume().track("thumbnail"), range);
		try {
			if (c.read === null) {
				await expect(consumer.next()).rejects.toThrow(RangeError);
				return;
			}
			for (const at of c.read) {
				const still = await consumer.next();
				expect(still?.payload).toEqual(bytes(String(at)));
				expect(still?.timestamp.value).toBe(at);
			}
			let ended = false;
			const rest = consumer.next().then((still) => {
				expect(still).toBeUndefined();
				ended = true;
			});
			await settle();
			expect(ended).toBe(c.ends);
			consumer.close();
			await rest;
		} finally {
			consumer.close();
			broadcast.close();
		}
	});
}

test("closing a range still waiting on the track's timescale ends its read", async () => {
	const broadcast = new Moq.Broadcast.Producer();
	// Nothing answers for the track, so its timescale never arrives.
	const consumer = new Consumer(broadcast.consume().track("thumbnail"), { start: Moq.Time.Timestamp.fromMillis(0) });
	const read = consumer.next();
	consumer.close();
	expect(await read).toBeUndefined();
	broadcast.close();
});

test("a range ignores any frame past a group's image", async () => {
	const broadcast = new Moq.Broadcast.Producer();
	const track = defined(broadcast.createTrack("thumbnail", { timescale: Moq.Time.Timescale.MILLI, maxAge: null }));
	const at = (ms: number) => Moq.Time.Timestamp.fromMillis(ms);
	const group = track.appendGroup({ payload: bytes("one"), timestamp: at(0) });
	group.writeFrame({ payload: bytes("extra"), timestamp: at(1) });
	group.finish();
	track.writeFrame({ payload: bytes("two"), timestamp: at(10) });
	const consumer = new Consumer(broadcast.consume().track("thumbnail"), { start: at(0), end: at(10) });
	expect((await consumer.next())?.payload).toEqual(bytes("one"));
	expect((await consumer.next())?.payload).toEqual(bytes("two"));
	expect(await consumer.next()).toBeUndefined();
	broadcast.close();
});
