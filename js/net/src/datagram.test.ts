import { expect, test } from "bun:test";
import * as Broadcast from "./broadcast.ts";
import { Timescale, Timestamp } from "./time.ts";

/** A scale-less datagram's timestamp: its sequence. */
const seq = (sequence: bigint) => Timestamp.unscaled(sequence);

test("a broadcast keeps same-name datagram and stream tracks independent", async () => {
	const broadcast = new Broadcast.Producer();
	const streams = defined(broadcast.createTrack("audio"));
	const datagrams = defined(broadcast.createDatagrams("audio"));
	const reader = broadcast.consume().datagrams("audio");
	expect(hooks.appendNext(streams).start).toBe(0n);
	expect(datagrams.append(seq(0n), new Uint8Array([1]))).toBe(0n);
	expect(hooks.appendNext(streams).start).toBe(1n);
	expect((await reader.recv())?.sequence).toBe(0n);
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
	track.append(seq(0n), new Uint8Array([0]));
	const reader = track.consume();
	track.append(seq(1n), new Uint8Array([1]));
	track.finish();
	const cloned = reader.clone();
	expect((await reader.recv())?.sequence).toBe(1n);
	reader.close();
	expect((await cloned.recv())?.sequence).toBe(1n);
	expect(await reader.recv()).toBeUndefined();
	expect(await track.consume().recv()).toBeUndefined();
	reader.close();
	cloned.close();
});

test("a shared datagram buffer bounds both count and bytes for stalled readers", async () => {
	for (const size of [1, 16384, 65535]) {
		const track = new Datagram.Producer("test", {});
		const slow = track.consume();
		const fast = track.consume();
		for (let i = 0; i < 70; i++) {
			track.append(seq(BigInt(i)), new Uint8Array(size));
			expect((await fast.recv())?.sequence).toBe(BigInt(i));
		}
		track.finish();
		const kept = Math.min(64, Math.floor(65536 / size));
		expect((await slow.recv())?.sequence).toBe(BigInt(70 - kept));
		slow.close();
		fast.close();
	}
});

test("datagram inserts preserve repeats and reordering, and append past the high water mark", async () => {
	// Timed, so `append` picks the sequence: a scale-less timestamp names its own.
	const track = new Datagram.Producer("test", { timescale: Timescale.MILLI });
	const reader = track.consume();
	for (const sequence of [10n, 3n, 10n])
		track.insert({ sequence, timestamp: Timestamp.fromMillis(Number(sequence)), payload: new Uint8Array() });
	expect(track.append(Timestamp.fromMillis(11), new Uint8Array())).toBe(11n);
	for (const sequence of [10n, 3n, 10n, 11n]) expect((await reader.recv())?.sequence).toBe(sequence);
	track.insert({ sequence: (1n << 64n) - 1n, timestamp: Timestamp.fromMillis(0), payload: new Uint8Array() });
	expect(() => track.append(Timestamp.fromMillis(1), new Uint8Array())).toThrow(RangeError);
	track.finish();
	reader.close();
});

test("refused datagram writes spend neither sequences nor buffer space", async () => {
	const track = new Datagram.Producer("test", { timescale: Timescale.MILLI });
	const reader = track.consume();
	expect(() => track.append(seq(0n), new Uint8Array())).toThrow(TimestampMismatch);
	expect(() => track.append(Timestamp.fromMillis(1), new Uint8Array(65536))).toThrow();
	expect(track.append(Timestamp.fromMicros(1234), new Uint8Array([7]))).toBe(0n);
	expect((await reader.recv())?.timestamp).toEqual(Timestamp.fromMillis(1));
	track.finish();
	reader.close();
});

test("a scale-less datagram's timestamp names its sequence", async () => {
	const track = new Datagram.Producer("test", {});
	const reader = track.consume();
	expect(() => track.append(Timestamp.fromMillis(1), new Uint8Array())).toThrow(TimestampMismatch);
	// Another key than the sequence is a mismatch.
	expect(() => track.insert({ sequence: 4n, timestamp: seq(5n), payload: new Uint8Array() })).toThrow(
		TimestampMismatch,
	);
	expect(track.append(seq(4n), new Uint8Array())).toBe(4n);
	const received = await reader.recv();
	expect(received?.sequence).toBe(4n);
	expect(received?.timestamp).toEqual(seq(4n));
	track.finish();
	reader.close();
});

test("an abort or local close wakes datagram reads with its exact result", async () => {
	const track = new Datagram.Producer("test", {});
	const reader = track.consume();
	track.append(seq(0n), new Uint8Array([1]));
	const cause = new StreamError(StreamCode.Unauthorized);
	track.abort(cause);
	await expect(reader.recv()).rejects.toBe(cause);
	const live = new Datagram.Producer("live", {});
	const local = live.consume();
	const read = local.recv();
	local.close(cause);
	await expect(read).rejects.toBe(cause);
	reader.close();
	live.finish();
});

test("each datagram reader owns its copy, and edits never reach the shared byte bound", async () => {
	const track = new Datagram.Producer("test", {});
	const first = track.consume();
	const second = track.consume();
	// Two of these fit the 64 KiB bound; a third evicts exactly one.
	const size = 30_000;
	track.append(seq(0n), new Uint8Array(size).fill(5));
	track.append(seq(1n), new Uint8Array(size).fill(6));

	const edited = await first.recv();
	if (!edited) throw new Error("missing datagram");
	edited.payload[0] = 9;
	edited.sequence = 7n;
	const read = await second.recv();
	expect(read?.sequence).toBe(0n);
	expect(read?.payload[0]).toBe(5);
	expect(read?.payload.byteLength).toBe(size);

	// Replacing a returned payload must not change what eviction subtracts.
	edited.payload = new Uint8Array(0);
	track.append(seq(2n), new Uint8Array(size).fill(7));
	expect((await second.recv())?.payload[0]).toBe(6);
	expect((await second.recv())?.payload[0]).toBe(7);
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
	track.append(seq(0n), new Uint8Array([1]));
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
	track.append(seq(0n), new Uint8Array([2]));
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
	producer.append(seq(0n), Uint8Array.of(1));
	producer.finish();
	for (const consumer of [observer, copy]) {
		expect((await consumer.recv())?.payload).toEqual(Uint8Array.of(1));
		expect(await consumer.recv()).toBeUndefined();
		consumer.close();
	}
});
