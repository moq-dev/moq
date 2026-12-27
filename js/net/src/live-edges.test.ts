import { expect, onTestFinished, spyOn, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import * as cache from "./cache.ts";
import { accept } from "./connection/accept.ts";
import { connect } from "./connection/connect.ts";
import { defined } from "./defined.test-util.ts";
import { StreamCode, StreamError } from "./error.ts";
import type { Consumer as GroupConsumer, Producer as GroupProducer } from "./group.ts";
import * as Ietf from "./ietf/version.ts";
import { hooks } from "./internal.ts";
import * as Lite from "./lite/version.ts";
import { createMockTransportPair } from "./mock.ts";
import { Producer as OriginProducer } from "./origin.ts";
import * as Path from "./path.ts";
import { everyRange } from "./subscription.test-util.ts";
import { Timescale, Timestamp } from "./time.ts";
import { type Info, Subscription, Producer as TrackProducer } from "./track.ts";
import { LIMITS } from "./util/limits.ts";
import { wireOf } from "./wire.ts";

// What the cache bills each frame beside its payload.
const SLOT = 256;
const SIZE = 1024;
const FRAME = SLOT + SIZE;

// A session with room for `frames` frames across the live edges of its tracks.
function session(frames: number) {
	// Keep the clock through producer.close() in the finish hooks. The preload resets it last.
	new Manual().install();
	const pool = new cache.Pool({ expiry: cache.DEFAULT_EXPIRY });
	const edges = new cache.Edges(frames * FRAME);
	const track = (name: string, info: Partial<Info> = {}) => {
		const producer = new TrackProducer(name, { maxAge: null, ...info });
		hooks.poolTrack(producer, pool, edges);
		onTestFinished(() => producer.close());
		return producer;
	};
	return { edges, track };
}

function write(group: GroupProducer, fill = 1): void {
	group.writeFrame({ payload: new Uint8Array(SIZE).fill(fill), timestamp: Timestamp.unscaled(group.start) });
}

function held(group: GroupProducer): number {
	return hooks.groupCacheBytes(group) / FRAME;
}

function evicted(group: GroupConsumer): boolean {
	const closed = group.closed.peek();
	return closed instanceof StreamError && closed.code === StreamCode.Evicted;
}

// Let priorities changed since reach the budget.
const settled = () => yieldNow();

test("the live-edge budget defaults to Rust's", () => {
	expect(LIMITS.liveEdges).toBe(256 * 1024 * 1024);
});

test("a session past its live-edge budget sheds the edge that moved longest ago", () => {
	const { edges, track } = session(3);
	const tracks = ["a", "b", "c", "d"].map((name) => track(name));
	const groups = tracks.map((producer) => {
		const group = hooks.appendNext(producer);
		write(group);
		group.finish();
		return group;
	});
	expect(groups.map(held)).toEqual([0, 1, 1, 1]);
	expect(edges.used).toBe(3 * FRAME);

	// The shed group is never handed out as an empty or whole one, while the kept ones still read.
	const read = tracks.map((producer) => {
		const reader = producer.subscribe();
		const group = reader.tryRecvGroup();
		const frame = group?.tryReadFrame();
		reader.close();
		return frame?.payload.length;
	});
	expect(read).toEqual([undefined, SIZE, SIZE, SIZE]);
	const late = groups[0].consume();
	expect(late.tryReadFrame()).toBeUndefined();
	expect(evicted(late)).toBe(true);
});

test("the lowest priority pays first, the subscriber's over the publisher's", async () => {
	const { edges, track } = session(3);
	const old = track("old", { priority: 9 });
	const low = track("low", { priority: 1 });
	const lowest = track("lowest", { priority: 100 });
	const reader = lowest.subscribe(everyRange(Subscription.default(), { priority: -5 }));
	const groups = [old, low, lowest].map((producer) => {
		const group = hooks.appendNext(producer);
		write(group);
		return group;
	});
	await settled();

	const next = hooks.appendNext(track("next", { priority: 9 }));
	write(next);
	expect([...groups, next].map(held)).toEqual([1, 1, 0, 1]);
	write(next);
	expect([...groups, next].map(held)).toEqual([1, 0, 0, 2]);
	expect(edges.used).toBe(3 * FRAME);

	// Raised while it holds nothing, it pays last once it grows again.
	reader.update(everyRange(Subscription.default(), { priority: 5 }));
	await settled();
	write(groups[2]);
	expect([...groups, next].map(held)).toEqual([0, 0, 1, 2]);
	reader.close();
});

test("the frames readers took go before any unread edge", () => {
	const { edges, track } = session(4);
	const quiet = hooks.appendNext(track("quiet"));
	write(quiet);
	const busy = track("busy", { priority: 50 });
	const reader = busy.subscribe();
	const group = hooks.appendNext(busy);
	write(group, 0);
	const reading = reader.tryRecvGroup();
	for (let i = 1; i <= 20; i++) {
		expect(reading?.tryReadFrame()?.payload[0]).toBe(i - 1);
		write(group, i);
		expect(edges.used).toBeLessThanOrEqual(4 * FRAME);
	}
	expect(held(quiet)).toBe(1);
	// The reader that kept up lost nothing.
	expect(reading?.tryReadFrame()?.payload[0]).toBe(20);
	expect(reading?.closed.peek()).toBeUndefined();
	reader.close();
});

test("the edge being written keeps its newest frame, and a reader short of what went is evicted", () => {
	const { edges, track } = session(2);
	const producer = track("only");
	const reader = producer.subscribe();
	const group = hooks.appendNext(producer);
	write(group, 0);
	const reading = reader.tryRecvGroup();
	for (let i = 1; i <= 5; i++) write(group, i);
	expect(held(group)).toBe(2);
	expect(edges.used).toBe(2 * FRAME);
	expect(reading?.tryReadFrame()).toBeUndefined();
	expect(reading && evicted(reading)).toBe(true);
	reader.close();
});

test("an edge still receiving a frame is given up rather than passed off as whole", async () => {
	const { edges, track } = session(2);
	const quiet = track("quiet");
	const reader = quiet.subscribe();
	const group = hooks.appendNext(quiet);
	const frame = group.createFrame({ size: SIZE, timestamp: Timestamp.unscaled(group.start) });
	frame.write(new Uint8Array(SIZE / 2));
	const reading = reader.tryRecvGroup();

	const next = hooks.appendNext(track("next"));
	write(next);
	write(next);
	expect(edges.used).toBe(2 * FRAME);
	expect(held(next)).toBe(2);
	expect(group.closed.peek()).toBeInstanceOf(Error);
	expect(() => frame.write(new Uint8Array(SIZE / 2))).toThrow();
	expect(reading && evicted(reading)).toBe(true);

	// The track goes on with the next group.
	const after = hooks.appendNext(quiet);
	write(after);
	expect(held(after)).toBe(1);
	await settled();
	expect(reader.tryRecvGroup()?.start).toBe(after.start);
	reader.close();
});

test("a slow streamed frame outlives the frames taken before it", async () => {
	const { track } = session(2);
	const producer = track("stream");
	const reader = producer.subscribe();
	const group = hooks.appendNext(producer);
	write(group);
	const frame = group.createFrame({ size: SIZE, timestamp: Timestamp.unscaled(group.start) });
	frame.write(new Uint8Array(SIZE / 2));
	const reading = reader.tryRecvGroup();
	reading?.tryReadFrame();
	const streaming = reading && (await hooks.readGroupFrame(reading, false));
	expect(streaming?.chunks).toBeDefined();

	const other = hooks.appendNext(track("other", { priority: 9 }));
	write(other);
	expect(group.closed.peek()).toBeUndefined();
	frame.write(new Uint8Array(SIZE / 2));
	frame.finish();
	expect(held(group)).toBe(1);
	reader.close();
});

test("shedding a finished edge frees what its readers have yet to read", () => {
	const { track } = session(2);
	const quiet = track("quiet");
	const [reading, unread] = [quiet.subscribe(), quiet.subscribe()];
	const group = hooks.appendNext(quiet);
	write(group);
	write(group);
	group.finish();
	const taken = reading.tryRecvGroup();
	const next = hooks.appendNext(track("next", { priority: 9 }));
	write(next);
	write(next);
	expect(held(group)).toBe(0);
	const other = unread.tryRecvGroup();
	for (const reader of [taken, other]) {
		expect(reader?.tryReadFrame()).toBeUndefined();
		expect(reader && evicted(reader)).toBe(true);
	}
	reading.close();
	unread.close();
});

test("a shed live edge still anchors later live joins", () => {
	const { track } = session(1);
	const edge = track("edge", { timescale: Timescale.MILLI });
	for (const millis of [18_000, 19_000, 20_000]) {
		const group = hooks.createEmpty(edge, BigInt(millis));
		group.writeFrame({ payload: new Uint8Array(SIZE), timestamp: Timestamp.fromMillis(millis) });
		group.finishAt(BigInt(millis + 1_000));
	}

	// A second track pushes the newest group past the session budget, shedding it while it remains cached.
	const other = track("other");
	const next = hooks.appendNext(other);
	write(next);
	expect(held(next)).toBe(1);

	const reader = edge.subscribe({ ranges: [{ start: { live: { min: null, max: Duration.secs(5) } } }] });
	expect(reader.tryRecvGroup()?.start).toBe(20_000n);
	reader.close();
});

test("shedding an open edge cuts a released mirror", () => {
	const cut = spyOn(hooks, "cutGroup");
	const { track } = session(1);
	const producer = track("open");
	const reader = producer.subscribe();
	const group = hooks.appendNext(producer);
	write(group);
	const handed = defined(reader.tryRecvGroup());
	handed.close();

	const other = track("other");
	const next = hooks.appendNext(other);
	write(next);

	expect(cut).toHaveBeenCalledWith(handed, group);
	cut.mockRestore();
	reader.close();
});

// A finished group shed before its reader took it is brought back whole on a flight, as for a reader
// that joins after the shed.
test("a reader handed a finished edge after its shed reads it on a flight", async () => {
	const { track } = session(2);
	const quiet = track("quiet");
	const requests = quiet.requests();
	const buffered = quiet.subscribe();
	const group = hooks.appendNext(quiet);
	write(group, 1);
	write(group, 2);
	group.finish();
	const next = hooks.appendNext(track("next", { priority: 9 }));
	write(next);
	write(next);
	expect(held(group)).toBe(0);

	const late = quiet.subscribe();
	const readers = [buffered, late].map((reader) => defined(reader.tryRecvGroup()));
	const reading = Promise.all(readers.map((reader) => reader.readFrame()));
	const fill = defined(await requests.requestedFill());
	expect([fill.start, fill.frameStart(fill.start)]).toEqual([group.start, 0]);
	const flight = defined(fill.accept(fill.start));
	fill.close();
	write(flight, 1);
	write(flight, 2);
	flight.finish();
	expect((await reading).map((frame) => frame?.payload[0])).toEqual([1, 1]);
	for (const reader of readers) {
		expect((await reader.readFrame())?.payload[0]).toBe(2);
		expect(await reader.readFrame()).toBeUndefined();
	}
	buffered.close();
	late.close();
	requests.close();
});

test("only the live edge of an open track is billed", async () => {
	const { edges, track } = session(100);
	const producer = track("track");
	const first = hooks.appendNext(producer);
	write(first);
	write(first);
	expect(edges.used).toBe(2 * FRAME);
	const second = hooks.appendNext(producer);
	expect(edges.used).toBe(0);
	write(second);
	write(first);
	expect(edges.used).toBe(FRAME);
	hooks.abortGroup(second, new Error("reset"));
	await settled();
	expect(edges.used).toBe(0);
	write(hooks.appendNext(producer));
	expect(edges.used).toBe(FRAME);
	producer.close();
	expect(edges.used).toBe(0);
});

// Whatever a peer writes, reads and priorities interleaving, the bill matches what the edges hold,
// stays within the budget, and every reader sees each group's frames in order or an error.
test.each(["none", "deflate"] as const)(
	"the bill matches the live edges under any interleaving, %s",
	async (compression) => {
		let seed = 1;
		const random = (n: number) => {
			seed = (Math.imul(seed, 1103515245) + 12345) & 0x7fffffff;
			return (seed >>> 8) % n;
		};
		const { edges, track } = session(12);
		const tracks = Array.from({ length: 6 }, (_, i) => {
			const producer = track(`${i}`, { priority: i % 3, compression });
			return {
				producer,
				reader: producer.subscribe(),
				group: undefined as GroupProducer | undefined,
				reading: undefined as GroupConsumer | undefined,
				written: 0,
				next: 0,
			};
		});
		let shed = 0;
		for (let step = 0; step < 5_000; step++) {
			const t = tracks[random(tracks.length)];
			const op = random(20);
			if (op === 0 || !t.group || t.group.closed.peek() !== undefined) {
				if (t.group?.closed.peek() === undefined) t.group?.finish();
				t.group = hooks.appendNext(t.producer);
				t.written = 0;
			} else if (op === 1) t.group.finish();
			else if (op === 2) t.reader.update(everyRange(Subscription.default(), { priority: random(5) }));
			else if (op < 12) write(t.group, t.written++);
			else {
				if (!t.reading || t.reading.done) {
					if (t.reading?.closed.peek() instanceof Error) shed++;
					t.reading?.close();
					t.reading = t.reader.tryRecvGroup();
					t.next = 0;
				}
				const frame = t.reading?.tryReadFrame();
				if (frame) expect(frame.payload[0]).toBe(t.next++ & 0xff);
			}
			if (step % 7 === 0) await settled();
			expect(edges.used).toBeLessThanOrEqual(12 * FRAME);
		}
		await settled();
		// A compressed frame is billed its inflated copy before any reader makes one.
		const sum = tracks.reduce((bytes, { group }) => bytes + (group ? hooks.groupCacheBytes(group) : 0), 0);
		if (compression === "none") expect(edges.used).toBe(sum);
		expect(shed).toBeGreaterThan(0);
		for (const { reader, reading } of tracks) {
			reading?.close();
			reader.close();
		}
	},
);

// Every track a session receives, whatever its broadcast, bills one budget.
test.each([
	["lite", Lite.ALPN_07],
	["ietf", Ietf.ALPN.DRAFT_22],
])("a %s session bills the live edges of its broadcasts together", async (_, alpn) => {
	const billed = new Set<cache.Edges>();
	const move = cache.Edges.prototype.move;
	const spy = spyOn(cache.Edges.prototype, "move").mockImplementation(function (this: cache.Edges, edge, bytes) {
		billed.add(this);
		move.call(this, edge, bytes);
	});
	onTestFinished(() => spy.mockRestore());
	onTestFinished(new Manual().install().close);

	const url = new URL("https://localhost/");
	const pair = createMockTransportPair(alpn);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect({ url, transport: pair.client }),
		accept({ transport: pair.server, url, publish: origin.consume() }),
	]);
	const readers = ["a", "b"].map((name) => {
		const route = origin.route(Path.from(name));
		const producer = route.broadcast.createTrack("video", { timescale: Timescale.MILLI });
		if (!producer) throw new Error("track not created");
		const group = hooks.appendNext(producer);
		group.writeFrame({ payload: new Uint8Array(SIZE), timestamp: Timestamp.fromMillis(0) });
		route.announce();
		const remote = wireOf(client).consume(Path.from(name));
		return { remote, sub: remote.track("video").subscribe() };
	});
	for (const { sub } of readers) {
		const group = await sub.recvGroup();
		expect((await group?.readFrame())?.payload.length).toBe(SIZE);
	}
	expect(billed.size).toBe(1);
	expect([...billed][0].used).toBe(2 * FRAME);
	for (const { remote, sub } of readers) {
		sub.close();
		remote.close();
	}
	client.abort();
	server.abort();
});
