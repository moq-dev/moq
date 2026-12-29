import { expect, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import { Signal } from "@moq/signals";
import { Allocator, cut } from "./bandwidth.ts";
import { Budget } from "./connection/budget.ts";
import { CUT, Drop, readings, SWELL } from "./connection/drop.test-util.ts";
import type { Upload } from "./connection/uplink.test-util.ts";
import { Egress, egressOf } from "./egress.ts";
import { ALPN_06, Version } from "./lite/version.ts";
import { createMockTransportPair, manual } from "./mock.ts";
import { Stream, Writer } from "./stream.ts";
import { Producer as TrackProducer } from "./track.ts";

/** A stream whose peer acknowledged `out` of what was `written` to it. */
class Fake {
	sendOrder = 0;
	reads = 0;
	written: number;
	out: number | undefined;
	constructor(written: number, out: number | undefined) {
		this.written = written;
		this.out = out;
	}
	async delivered() {
		this.reads++;
		return this.out;
	}
}

/** Every stream's bytes, without what each track owes of them. */
async function totals(egress: Egress) {
	const reading = await egress.read();
	return reading && { delivered: reading.delivered, outstanding: reading.outstanding };
}

/**
 * Replay the traced drop, giving the video group up on each cut its reservation counts, as an encoder does,
 * for a keyframe `wait` readings later. Without a `wait`, the trace runs as it was.
 */
async function replay(wait?: number) {
	using _clock = manual();
	const drop = new Drop();
	const budget = new Budget();
	const estimate = new Signal<number | undefined>(undefined);
	const allocator = new Allocator(estimate);
	const video = new TrackProducer("video", { priority: 60 });
	const reader = video.subscribe();
	const share = allocator.reserve(video.demand(), 4_000_000);
	const open = (group: bigint) => drop.uplink.open(Number(group), { track: video.demand(), group });
	const traced = open(0n);
	traced.head = 20_000;
	let stream: Upload | undefined = traced;
	const rates: number[] = [];
	/** The ticks the budget was cut at for a backlog, and those the group was given up at. */
	const cuts: number[] = [];
	const given: number[] = [];
	/** The tick the replacement's keyframe was acknowledged by. */
	let keyed = Number.POSITIVE_INFINITY;
	for (let tick = 0; tick < readings.length; tick++) {
		const reading = await drop.next([{ stream: traced, share: 1 }]);
		const rate = budget.next(reading);
		rates.push(rate);
		estimate.set(rate);
		if (budget.limit !== undefined) {
			cuts.push(tick);
			cut(allocator, { limit: budget.limit, tracks: reading.egress.tracks });
		}
		if (wait !== undefined && share.cuts.peek() > given.length) {
			given.push(tick);
			stream?.reset();
			stream = undefined;
		}
		if (!stream && tick === (given.at(-1) ?? 0) + (wait ?? 0)) {
			stream = open(BigInt(tick));
			stream.write(KEYFRAME);
			stream.head = KEYFRAME;
		} else if (stream && stream !== traced) {
			stream.write(Math.round((rate * 0.85) / 8 / 10));
			if (stream.acknowledged >= KEYFRAME) keyed = Math.min(keyed, tick);
		}
	}
	share.close();
	allocator.close();
	reader.close();
	video.close();
	return { rates, cuts, given, keyed };
}

/** A keyframe worth 0.2 s of the link the trace drops to. */
const KEYFRAME = 12_000;

test("a traced uplink drop stalls at the least while its backlog stands", async () => {
	const { rates, cuts } = await replay();
	expect(cuts[0]).toBe(CUT);
	expect(cuts.length).toBeGreaterThan(1);
	expect(rates.slice(20, 57)).toEqual(new Array(37).fill(64_000));
});

test("the keyframe replacing a traced drop's backlog is never given up before the peer has it", async () => {
	// Sent into a queue still full, it loses its first packet, so nothing of it is acknowledged for a second.
	const { rates, cuts, given, keyed } = await replay(0);
	// The round trip alone lowered the budget first, which says nothing of what is queued here.
	expect(rates[SWELL]).toBeLessThan(rates[SWELL - 1]);
	expect(cuts[0]).toBe(CUT);
	expect(cuts.filter((tick) => tick > CUT && tick < keyed).length).toBeGreaterThan(1);
	expect(given).toEqual([CUT]);
	// The link was never seen to take anything, so the budget climbs from its least.
	expect(rates.at(-1)).toBeGreaterThan(4 * 64_000);
});

test("giving up a traced drop's backlog recovers under the new link rate at once", async () => {
	const { rates, given, keyed } = await replay(1);
	expect(given[0]).toBe(CUT);
	expect(rates[CUT + 1]).toBeCloseTo(387_000, -4);
	expect(keyed).toBeLessThan(CUT + 15);
	expect(given.filter((tick) => tick <= keyed)).toEqual([CUT]);
	for (const rate of rates.slice(CUT + 1, keyed)) {
		expect(rate).toBeGreaterThan(380_000);
		expect(rate).toBeLessThan(500_000);
	}
});

test("sums what every open stream delivered and still owes", async () => {
	const egress = new Egress();
	const video = new Fake(1_000, 400);
	const audio = new Fake(50, 50);
	egress.add(video);
	egress.add(audio);
	expect(await totals(egress)).toEqual({ delivered: 450, outstanding: 600 });

	video.out = 900;
	expect(await totals(egress)).toEqual({ delivered: 950, outstanding: 100 });
});

test("a stream with nothing new costs no call into the transport", async () => {
	const egress = new Egress();
	const stream = new Fake(50, 50);
	egress.add(stream);
	await egress.read();
	await egress.read();
	expect(stream.reads).toBe(1);

	stream.written = 80;
	expect(await totals(egress)).toEqual({ delivered: 50, outstanding: 30 });
});

test("a finished stream delivered everything, even between two readings", async () => {
	const egress = new Egress();
	const stream = new Fake(500, 0);
	egress.add(stream);
	egress.finish(stream);
	expect(await totals(egress)).toEqual({ delivered: 500, outstanding: 0 });
	expect(stream.reads).toBe(0);
});

test("a reset stream keeps what it delivered and owes nothing", async () => {
	const egress = new Egress();
	// Most of the group is still in the page, while the prefix has crossed the congestion window.
	const stream = new Fake(100_000, 20_000);
	egress.add(stream);
	expect(await totals(egress)).toEqual({ delivered: 20_000, outstanding: 80_000 });
	stream.out = 30_000;
	egress.drop(stream);
	await yieldNow();
	expect(await totals(egress)).toEqual({ delivered: 30_000, outstanding: 0 });
});

test("a transport that cannot tell reads as unknown rather than as an empty queue", async () => {
	const egress = new Egress();
	egress.add(new Fake(10, undefined));
	expect(await egress.read()).toBeUndefined();
});

test("a session's groups are counted until they are delivered", async () => {
	const { client } = createMockTransportPair(ALPN_06);
	let acknowledged = 0;
	const create = client.createUnidirectionalStream.bind(client);
	client.createUnidirectionalStream = async (options) =>
		Object.assign(await create(options), { getStats: async () => ({ bytesAcknowledged: acknowledged }) }) as never;
	const never = new Promise<never>(() => {});
	const open = () =>
		Writer.tryOpen(client, { version: Version.DRAFT_06, cancel: never, group: true }) as Promise<Writer>;

	const group = await open();
	await group.write(new Uint8Array(100));
	acknowledged = 40;
	expect(await totals(egressOf(client))).toEqual({ delivered: 40, outstanding: 60 });

	group.close();
	await group.closed;
	expect(await totals(egressOf(client))).toEqual({ delivered: 100, outstanding: 0 });

	const late = await open();
	await late.write(new Uint8Array(100));
	acknowledged = 10;
	late.reset(new Error("too old"));
	await yieldNow();
	expect(await totals(egressOf(client))).toEqual({ delivered: 110, outstanding: 0 });
	client.close();
});

test("a fetch answered on the peer's stream counts too", async () => {
	using _clock = manual();
	const writable = Object.assign(new WritableStream(), { getStats: async () => ({ bytesAcknowledged: 30 }) });
	const quic = {
		incomingBidirectionalStreams: new ReadableStream({
			start: (controller) => controller.enqueue({ readable: new ReadableStream(), writable }),
		}),
	} as never;
	const fetch = await Stream.accept(quic, Version.DRAFT_06);
	await fetch?.writer.write(new Uint8Array(100));
	expect(await totals(egressOf(quic))).toEqual({ delivered: 30, outstanding: 70 });
});

/** The video group a stream carries, with the bytes of its first frame. */
class Group extends Fake {
	head?: number;
	constructor(written: number, out: number, head?: number) {
		super(written, out);
		this.head = head;
	}
}

test("a track is judged by its newest open group, and by whether the peer has a frame to start from", async () => {
	const egress = new Egress();
	const track = new TrackProducer("video", { priority: 60 }).demand();
	const newest = async () => (await egress.read())?.tracks.get(track);
	const old = new Group(50_000, 10_000, 9_000);
	const next = new Group(30_000, 0);
	egress.add(old, { track, group: 1n });
	expect(await newest()).toMatchObject({ group: 1n, outstanding: 40_000, headAcked: true, afterHead: 41_000 });

	// Nothing waits behind a first frame still being written.
	egress.add(next, { track, group: 2n });
	expect(await newest()).toMatchObject({ group: 2n, outstanding: 30_000, headAcked: false, afterHead: 0 });
	next.head = 20_000;
	next.out = 19_999;
	expect(await newest()).toMatchObject({ headAcked: false, afterHead: 10_000, progress: { acked: 1n } });
	next.out = 20_000;
	expect(await newest()).toMatchObject({ outstanding: 10_000, headAcked: true, progress: { acked: 2n } });

	// Caught up, it is still the newest, whatever an older group owes.
	next.out = 30_000;
	expect(await newest()).toMatchObject({ group: 2n, outstanding: 0 });
	// A group sent twice is as far behind as its slower copy.
	egress.add(new Group(30_000, 5_000, 20_000), { track, group: 2n });
	expect(await newest()).toMatchObject({ group: 2n, outstanding: 25_000, headAcked: false });
});

test("a newest group sent after an older one that still owes bytes waits on it", async () => {
	const egress = new Egress();
	const track = new TrackProducer("video", { priority: 60 }).demand();
	const waiting = async () => (await egress.read())?.tracks.get(track)?.waiting;
	const old = new Group(50_000, 10_000, 9_000);
	const next = new Group(30_000, 0);
	next.sendOrder = 1;
	egress.add(old, { track, group: 1n });
	egress.add(next, { track, group: 2n });
	// Newest first, as live video is sent, the older one queues behind.
	expect(await waiting()).toBe(false);
	// Oldest first, as a backfill is sent, until it is across.
	old.sendOrder = 2;
	expect(await waiting()).toBe(true);
	old.out = 50_000;
	expect(await waiting()).toBe(false);
	// Another track's group ahead of it is not this one's backlog.
	const other = new Group(50_000, 0);
	other.sendOrder = 3;
	egress.add(other, { track: new TrackProducer("audio", { priority: 80 }).demand(), group: 1n });
	expect(await waiting()).toBe(false);
});

test("a group acknowledged whole before a reading, or never marked, still counts as reached", async () => {
	const egress = new Egress();
	const track = new TrackProducer("video", { priority: 60 }).demand();
	const whole = new Group(500, 0);
	egress.add(whole, { track, group: 3n });
	egress.finish(whole);
	// One ended out of order says nothing new.
	const late = new Group(500, 0, 100);
	egress.add(late, { track, group: 2n });
	egress.finish(late);
	egress.add(new Group(10, 0), { track, group: 4n });
	expect((await egress.read())?.tracks.get(track)?.progress.acked).toBe(3n);
});
