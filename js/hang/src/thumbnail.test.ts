import { expect, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import * as Moq from "@moq/net";
import { defined } from "./defined.test-util.ts";
import { Consumer } from "./thumbnail.ts";

const bytes = (text: string) => new TextEncoder().encode(text);
const frame = (text: string, key: bigint) => ({ payload: bytes(text), timestamp: Moq.Time.Timestamp.unscaled(key) });

test("reads the latest still, then each newer one", async () => {
	const broadcast = new Moq.Broadcast.Producer();
	const track = defined(broadcast.createTrack("thumbnail", {}));
	track.writeFrame(frame("old", 0n));
	track.writeFrame(frame("new", 1n));

	const consumer = new Consumer(broadcast.consume().track("thumbnail"));
	const still = await consumer.latest();
	expect(still?.payload).toEqual(bytes("new"));
	expect(still?.timestamp).toEqual(Moq.Time.Timestamp.unscaled(1n));

	const next = consumer.latest();
	track.writeFrame(frame("newer", 2n));
	expect((await next)?.payload).toEqual(bytes("newer"));

	track.finish();
	expect(await consumer.latest()).toBeUndefined();
	consumer.close();
	broadcast.close();
});

test("waits for the first still, and a close ends the wait", async () => {
	const broadcast = new Moq.Broadcast.Producer();
	const track = defined(broadcast.createTrack("thumbnail", {}));
	const consumer = new Consumer(broadcast.consume().track("thumbnail"));
	const first = consumer.latest();
	track.writeFrame(frame("first", 0n));
	expect((await first)?.payload).toEqual(bytes("first"));

	const pending = consumer.latest();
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
	const read = consumer.latest();
	// Let the read reach the partial frame, so the abort fails it mid-read.
	await yieldNow();
	partial.abort();
	track.writeFrame(frame("whole", 1n));
	expect((await read)?.payload).toEqual(bytes("whole"));
	consumer.close();
	broadcast.close();
});
