import { expect, onTestFinished, test } from "bun:test";
import { Manual } from "@moq/clock/test";
import { Producer as BroadcastProducer } from "./broadcast.ts";
import { defined } from "./defined.test-util.ts";
import { hooks } from "./internal.ts";
import { Timescale, Timestamp } from "./time.ts";

// An ordered metadata read returns groups in key order with headers alone, and a dropped one as its
// gap. Mirrors the libmoq `meta_reads_dropped_groups_as_gaps`.
test("an ordered metadata read returns gaps and header-only groups in key order", async () => {
	onTestFinished(new Manual().install().close);
	const broadcast = new BroadcastProducer();
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	const reader = broadcast
		.consume()
		.meta("video")
		.subscribe({ ranges: [{ start: 0n, order: "ascending" }] })
		.ordered();
	hooks.dropTrackGroups(track, 0n, 1n, { reason: "drop" });
	track.appendGroup({ payload: new Uint8Array(10), timestamp: Timestamp.fromMillis(1) }).finish();

	const gap = await reader.nextItem();
	expect(gap?.kind).toBe("gap");
	expect(gap?.kind === "gap" && [gap.start, gap.end]).toEqual([0n, 1n]);

	const group = defined((await reader.nextItem())?.group);
	expect(group.start).toBe(1n);
	const header = defined(await group.nextHeader());
	expect([header.size, header.timestamp.value]).toEqual([10, 1]);
	expect(await group.nextHeader()).toBeUndefined();

	reader.close();
	track.finish();
	broadcast.close();
});

test("metadata completion leaves headers readable and skips separate from groups", async () => {
	onTestFinished(new Manual().install().close);
	const broadcast = new BroadcastProducer();
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	const requests = track.requests();
	const reader = broadcast
		.consume()
		.meta("video")
		.subscribe({ ranges: [{ start: 0n, order: "ascending" }] })
		.ordered();
	const first = track.appendGroup({ payload: new Uint8Array(10), timestamp: Timestamp.fromMillis(0) });
	const group = defined(await reader.nextGroup());
	const finished = group.finished();
	first.finishAt(3n);
	expect(await finished).toBe(0);
	expect(group.end).toBe(3n);
	expect(group.index).toBe(0);
	expect((await group.nextHeader())?.size).toBe(10);
	group.close();
	requests.skipGroups(3n, 7n);
	expect(reader.isSkipped(3n, 7n)).toBeTrue();
	expect(await reader.nextSkip()).toEqual({ start: 3n, end: 7n });
	requests.close();
	reader.close();
	track.finish();
	broadcast.close();
});

test("an ordered metadata reader reports the largest location before reading up to it", async () => {
	onTestFinished(new Manual().install().close);
	const broadcast = new BroadcastProducer();
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	const write = (at: number) =>
		track.appendGroup({ payload: new Uint8Array(10), timestamp: Timestamp.fromMillis(at) }).finish();
	write(10);
	write(20);
	const reader = broadcast
		.consume()
		.meta("video")
		.subscribe({ ranges: [{ start: 0n, order: "ascending" }] })
		.ordered();
	expect((await reader.largest())?.group).toBe(20n);
	expect((await reader.nextGroup())?.start).toBe(10n);
	expect((await reader.nextGroup())?.start).toBe(20n);
	write(30);
	expect((await reader.largest())?.group).toBe(30n);
	track.finish();
	expect(await reader.largest()).toBeUndefined();
	reader.close();
	broadcast.close();
});
