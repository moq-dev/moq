import { afterEach, beforeEach, expect, test } from "bun:test";
import { Duration, type Installed } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import * as Broadcast from "./broadcast.ts";
import { Timescale, Timestamp } from "./time.ts";

/** A scale-less datagram's timestamp: a bare key. */
const seq = (sequence: bigint) => Timestamp.unscaled(sequence);

// A track holds a datagram for a short age, so time moves only when a test moves it.
let clock: Manual;
let installed: Installed;
beforeEach(() => {
	clock = new Manual();
	installed = clock.install();
});
afterEach(() => installed.close());

test("a broadcast keeps same-name datagram and stream tracks independent", async () => {
	const broadcast = new Broadcast.Producer();
	const streams = defined(broadcast.createTrack("audio"));
	const datagrams = defined(broadcast.createDatagrams("audio"));
	const reader = broadcast.consume().datagrams("audio");
	expect(hooks.appendNext(streams).start).toBe(0n);
	datagrams.write({ timestamp: seq(0n), payload: new Uint8Array([1]) });
	expect(hooks.appendNext(streams).start).toBe(1n);
	expect((await reader.recv())?.timestamp.value).toBe(0);
	reader.close();
	datagrams.finish();
	streams.finish();
	broadcast.close();
});

import * as Datagram from "./datagram.ts";
import { defined } from "./defined.test-util.ts";
import { StreamCode, StreamError, TimestampMismatch } from "./error.ts";
import { hooks } from "./internal.ts";
import { wireOf } from "./wire.ts";

test("datagram readers start live, clone their cursor, and drain only an existing finish", async () => {
	const track = new Datagram.Producer("test", {});
	track.write({ timestamp: seq(0n), payload: new Uint8Array([0]) });
	const reader = track.consume();
	track.write({ timestamp: seq(1n), payload: new Uint8Array([1]) });
	track.finish();
	const cloned = reader.clone();
	expect((await reader.recv())?.timestamp.value).toBe(1);
	reader.close();
	expect((await cloned.recv())?.timestamp.value).toBe(1);
	expect(await reader.recv()).toBeUndefined();
	expect(await track.consume().recv()).toBeUndefined();
	reader.close();
	cloned.close();
});

test("a keyframe burst written before any read is held whole", async () => {
	const track = new Datagram.Producer("test", {});
	const reader = track.consume();
	for (let i = 0; i < 150; i++) track.write({ timestamp: seq(BigInt(i)), payload: new Uint8Array(1200) });
	for (let i = 0; i < 150; i++) expect((await reader.recv())?.timestamp.value).toBe(i);
	track.finish();
	reader.close();
});

test("a reader that stalls past the age resumes live", async () => {
	const track = new Datagram.Producer("test", {});
	const stalled = track.consume();
	const fresh = track.consume();
	for (let i = 0; i < 3; i++) track.write({ timestamp: seq(BigInt(i)), payload: new Uint8Array([i]) });
	expect((await fresh.recv())?.timestamp.value).toBe(0);
	await clock.advance(Duration.millis(21));
	track.write({ timestamp: seq(3n), payload: new Uint8Array([3]) });
	expect((await stalled.recv())?.timestamp.value).toBe(3);
	expect((await fresh.recv())?.timestamp.value).toBe(3);
	// Within the age, a write survives the wait.
	track.write({ timestamp: seq(4n), payload: new Uint8Array([4]) });
	await clock.advance(Duration.millis(20));
	expect((await stalled.recv())?.timestamp.value).toBe(4);
	stalled.close();
	fresh.close();
	track.finish();
});

test("a track ages its datagrams on the clock it captured, whichever is installed later", async () => {
	const track = new Datagram.Producer("test", {});
	const reader = track.consume();
	const later = new Manual();
	await later.advance(Duration.secs(1));
	const swapped = later.install();
	try {
		track.write({ timestamp: seq(0n), payload: new Uint8Array([0]) });
		expect((await reader.recv())?.timestamp.value).toBe(0);
		track.write({ timestamp: seq(1n), payload: new Uint8Array([1]) });
		await clock.advance(Duration.millis(21));
		track.write({ timestamp: seq(2n), payload: new Uint8Array([2]) });
		expect((await reader.recv())?.timestamp.value).toBe(2);
	} finally {
		swapped.close();
	}
	reader.close();
	track.finish();
});

test("a shared datagram buffer bounds the bytes a stalled reader holds", async () => {
	const budget = 212_992;
	const entry = 64;
	for (const [size, written] of [
		[65535, 40],
		[0, budget / entry + 5],
	]) {
		const track = new Datagram.Producer("test", {});
		const slow = track.consume();
		const fast = track.consume();
		for (let i = 0; i < written; i++) {
			track.write({ timestamp: seq(BigInt(i)), payload: new Uint8Array(size) });
			expect((await fast.recv())?.timestamp.value).toBe(i);
		}
		track.finish();
		const kept = Math.floor(budget / (size + entry));
		expect((await slow.recv())?.timestamp.value).toBe(written - kept);
		slow.close();
		fast.close();
	}
});

test("a datagram track holds only what a consumer has yet to read", async () => {
	const track = new Datagram.Producer("test", {});
	// Holding nothing for nobody, a late reader starts at the next write either way.
	track.write({ timestamp: seq(0n), payload: new Uint8Array([0]) });
	const fast = track.consume();
	const slow = track.consume();
	for (let i = 1; i <= 3; i++) track.write({ timestamp: seq(BigInt(i)), payload: new Uint8Array(65535) });
	for (let i = 1; i <= 3; i++) expect((await fast.recv())?.timestamp.value).toBe(i);
	// The slow reader still reads them all; a copy of it starts where it is.
	expect((await slow.recv())?.timestamp.value).toBe(1);
	const copy = slow.clone();
	slow.close();
	expect((await copy.recv())?.timestamp.value).toBe(2);
	expect((await copy.recv())?.timestamp.value).toBe(3);
	// With everything read, a reader joining now waits for the next write.
	const late = track.consume();
	track.write({ timestamp: seq(4n), payload: new Uint8Array([4]) });
	expect((await late.recv())?.timestamp.value).toBe(4);
	for (const reader of [fast, copy, late]) reader.close();
	track.finish();
});

test("datagram writes preserve repeats and reordering, whatever their key", async () => {
	const track = new Datagram.Producer("test", { timescale: Timescale.MILLI });
	const reader = track.consume();
	for (const millis of [10, 3, 10, 11])
		track.write({ timestamp: Timestamp.fromMillis(millis), payload: new Uint8Array() });
	for (const millis of [10, 3, 10, 11])
		expect((await reader.recv())?.timestamp).toEqual(Timestamp.fromMillis(millis));
	track.finish();
	reader.close();
});

test("refused datagram writes spend no buffer space", async () => {
	const track = new Datagram.Producer("test", { timescale: Timescale.MILLI });
	const reader = track.consume();
	expect(() => track.write({ timestamp: seq(0n), payload: new Uint8Array() })).toThrow(TimestampMismatch);
	expect(() => track.write({ timestamp: Timestamp.fromMillis(1), payload: new Uint8Array(65536) })).toThrow();
	track.write({ timestamp: Timestamp.fromMicros(1234), payload: new Uint8Array([7]) });
	expect((await reader.recv())?.timestamp).toEqual(Timestamp.fromMillis(1));
	track.finish();
	reader.close();
});

test("a scale-less datagram's timestamp is its bare key", async () => {
	const track = new Datagram.Producer("test", {});
	const reader = track.consume();
	expect(() => track.write({ timestamp: Timestamp.fromMillis(1), payload: new Uint8Array() })).toThrow(
		TimestampMismatch,
	);
	track.write({ timestamp: seq(4n), payload: new Uint8Array() });
	const received = await reader.recv();
	expect(received?.timestamp).toEqual(seq(4n));
	track.finish();
	reader.close();
});

test("a legacy wire key rides beside the datagram, out of the public type", async () => {
	const track = new Datagram.Producer("test", { timescale: Timescale.MILLI });
	const reader = hooks.observeDatagrams(track);
	hooks.writeDatagramWire(track, { timestamp: Timestamp.fromMillis(5), payload: Uint8Array.of(1) }, 42n);
	track.write({ timestamp: Timestamp.fromMillis(5), payload: Uint8Array.of(2) });
	const first = await hooks.recvDatagramWire(reader);
	expect(first?.wire).toBe(42n);
	expect(Object.keys(first?.datagram ?? {})).toEqual(["timestamp", "payload"]);
	expect((await hooks.recvDatagramWire(reader))?.wire).toBeUndefined();
	track.finish();
	reader.close();
});

test("a wire reset or local close wakes datagram reads with its exact result", async () => {
	const track = new Datagram.Producer("test", {});
	const reader = track.consume();
	track.write({ timestamp: seq(0n), payload: new Uint8Array([1]) });
	const cause = new StreamError(StreamCode.Unauthorized);
	hooks.abortDatagrams(track, cause);
	await expect(reader.recv()).rejects.toBe(cause);
	const live = new Datagram.Producer("live", {});
	const local = live.consume();
	const read = local.recv();
	local.close(cause);
	await expect(read).rejects.toBe(cause);
	reader.close();
	live.finish();
});

test("closing a datagram producer cancels its reads unless it finished", async () => {
	const track = new Datagram.Producer("test", {});
	const reader = track.consume();
	track.write({ timestamp: seq(0n), payload: new Uint8Array([1]) });
	track.close();
	await expect(reader.recv()).rejects.toMatchObject({ code: StreamCode.Cancel });

	const finished = new Datagram.Producer("finished", {});
	const drained = finished.consume();
	finished.write({ timestamp: seq(0n), payload: new Uint8Array([2]) });
	finished.finish();
	finished.close();
	expect((await drained.recv())?.payload).toEqual(new Uint8Array([2]));
	expect(await drained.recv()).toBeUndefined();
	expect(finished.closed.peek()).toBeNull();
});

test("closing the broadcast before its datagram producers sends readers to another route", async () => {
	const broadcast = new Broadcast.Producer();
	const consumer = broadcast.consume();
	const direct = defined(broadcast.createDatagrams("direct"));
	const reader = consumer.datagrams("direct");
	const pending = wireOf(consumer).requestedDatagrams();
	const requested = consumer.datagrams("requested");
	const accepted = defined(await pending).accept();

	broadcast.close();
	direct.close();
	accepted.close();
	await expect(reader.recv()).rejects.toMatchObject({ code: StreamCode.Unroutable });
	await expect(requested.recv()).rejects.toMatchObject({ code: StreamCode.Unroutable });
	reader.close();
	requested.close();
	consumer.close();
});

test("closing a datagram producer before its broadcast keeps the cancellation", async () => {
	const broadcast = new Broadcast.Producer();
	const track = defined(broadcast.createDatagrams("test"));
	const reader = track.consume();
	track.close();
	broadcast.close();
	await expect(reader.recv()).rejects.toMatchObject({ code: StreamCode.Cancel });
	reader.close();
});

test("finished datagrams drain after the broadcast and producer close", async () => {
	const broadcast = new Broadcast.Producer();
	const track = defined(broadcast.createDatagrams("test"));
	const reader = track.consume();
	track.write({ timestamp: seq(0n), payload: Uint8Array.of(1) });
	track.finish();
	broadcast.close();
	track.close();
	expect((await reader.recv())?.payload).toEqual(Uint8Array.of(1));
	expect(await reader.recv()).toBeUndefined();
	reader.close();
});

test("each datagram reader owns its copy, and edits never reach the shared byte bound", async () => {
	const track = new Datagram.Producer("test", {});
	const first = track.consume();
	const second = track.consume();
	// A reader that never reads holds them: three fit the byte bound, and a fourth evicts exactly one.
	const stalled = track.consume();
	const size = 60_000;
	track.write({ timestamp: seq(0n), payload: new Uint8Array(size).fill(5) });
	track.write({ timestamp: seq(1n), payload: new Uint8Array(size).fill(6) });

	const edited = await first.recv();
	if (!edited) throw new Error("missing datagram");
	edited.payload[0] = 9;
	edited.timestamp = seq(7n);
	const read = await second.recv();
	expect(read?.timestamp.value).toBe(0);
	expect(read?.payload[0]).toBe(5);
	expect(read?.payload.byteLength).toBe(size);

	// Replacing a returned payload must not change what eviction subtracts.
	edited.payload = new Uint8Array(0);
	track.write({ timestamp: seq(2n), payload: new Uint8Array(size).fill(7) });
	track.write({ timestamp: seq(3n), payload: new Uint8Array(size).fill(8) });
	expect((await second.recv())?.payload[0]).toBe(6);
	expect((await second.recv())?.payload[0]).toBe(7);
	expect((await second.recv())?.payload[0]).toBe(8);
	expect((await stalled.recv())?.payload[0]).toBe(6);
	stalled.close();
	first.close();
	second.close();
	track.finish();
});

test("datagram priority is the maximum of live consumers and releases atomically", () => {
	const track = new Datagram.Producer("test", {});
	const low = track.consume();
	const high = low.clone();
	low.setPriority(-3);
	high.setPriority(8);
	expect(track.priority.peek()).toBe(8);
	high.close();
	expect(track.priority.peek()).toBe(-3);
	expect(hooks.closeUnusedDatagrams(track)).toBe(false);
	low.close();
	expect(hooks.closeUnusedDatagrams(track)).toBe(true);
});

test("abandoned datagram requests leave neither a queued request nor a name claim", async () => {
	const broadcast = new Broadcast.Producer();
	const consumer = broadcast.consume();
	const pending = wireOf(consumer).requestedDatagrams();
	const left = consumer.datagrams("test");
	left.close();
	await Promise.resolve();
	const next = consumer.datagrams("test");
	const request = await pending;
	expect(request?.name).toBe("test");
	if (!request) throw new Error("missing request");
	const track = request.accept();
	track.write({ timestamp: seq(0n), payload: new Uint8Array([1]) });
	expect((await next.recv())?.payload).toEqual(new Uint8Array([1]));
	track.finish();
	next.close();
	consumer.close();
	broadcast.close();
});

test("creating a datagram track in the turn its queued request closes serves the name fresh", async () => {
	const broadcast = new Broadcast.Producer();
	const consumer = broadcast.consume();
	void wireOf(consumer).requestedDatagrams();
	const left = consumer.datagrams("test");
	left.close();
	const track = defined(broadcast.createDatagrams("test"));
	const next = consumer.datagrams("test");
	track.write({ timestamp: seq(0n), payload: new Uint8Array([2]) });
	expect((await next.recv())?.payload).toEqual(new Uint8Array([2]));
	track.finish();
	next.close();
	consumer.close();
	broadcast.close();
});

test("closing one waiting datagram consumer releases its info wait while another still waits", async () => {
	const track = hooks.pendingDatagrams("waiting");
	const request = hooks.datagramRequest(track, new Set());
	const first = track.consume();
	const second = track.consume();
	const info = first.info();
	const cause = new StreamError(StreamCode.Cancel);
	first.close(cause);
	await expect(info).rejects.toBe(cause);
	request.accept({ priority: 7 });
	expect((await second.info()).priority).toBe(7);
	second.close();
	track.finish();
});

test("accepting a datagram request with invalid info ends its readers with the validation error", async () => {
	const track = hooks.pendingDatagrams("invalid");
	const request = hooks.datagramRequest(track, new Set());
	const reader = track.consume();
	const info = reader.info();
	let refused: Error | null = null;
	try {
		request.accept({ priority: 128 });
	} catch (error) {
		refused = error as Error;
	}
	expect(refused).toBeInstanceOf(RangeError);
	await expect(info).rejects.toBe(refused);
	await expect(reader.recv()).rejects.toBe(refused);
	expect(await track.closed).toBe(refused);
	reader.close();
});

test("passive forwarding drains a finished track without adding demand", async () => {
	const producer = new Datagram.Producer("audio", {});
	const changes: (number | undefined)[] = [];
	const dispose = producer.priority.subscribe((value) => changes.push(value));
	const observer = hooks.observeDatagrams(producer);
	const copy = observer.clone();
	expect(changes).toEqual([]);
	dispose();
	expect(producer.priority.peek()).toBeUndefined();
	const reader = producer.consume();
	reader.setPriority(-7);
	expect(producer.priority.peek()).toBe(-7);
	reader.close();
	expect(producer.priority.peek()).toBeUndefined();
	producer.write({ timestamp: seq(0n), payload: Uint8Array.of(1) });
	producer.finish();
	for (const consumer of [observer, copy]) {
		expect((await consumer.recv())?.payload).toEqual(Uint8Array.of(1));
		expect(await consumer.recv()).toBeUndefined();
		consumer.close();
	}
});
