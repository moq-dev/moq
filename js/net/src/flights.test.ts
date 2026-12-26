// Flights: a reader past what the copy it reads still holds rides a copy of its own from a fill,
// and hands over to the live copy once within reach. Mirrors the Rust `group::Consumer::board`,
// `track::hand_over`, and `rs/moq-net/tests/integration/flights.rs`.
import { afterEach, beforeEach, expect, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import { DEFAULT_EXPIRY } from "./cache.ts";
import { useManualClock } from "./clock.test-util.ts";
import { defined } from "./defined.test-util.ts";
import { StreamCode, StreamError } from "./error.ts";
import { Encoder } from "./flate/encoder.ts";
import type { Consumer as GroupConsumer, Producer as GroupProducer } from "./group.ts";
import { hooks } from "./internal.ts";
import { withMax } from "./subscription.test-util.ts";
import { Timescale, Timestamp } from "./time.ts";
import { type FillGroups, type InfoInit, type Requests, Producer as TrackProducer } from "./track.ts";

const manual = useManualClock();

const PAYLOAD = 1024;
// Room for 31 frames, each charged 256 bytes past its payload, as the 32 MiB tail holds of 1 MiB
// ones. `group.test.ts` checks the real tail.
const TAIL = 40_000;
beforeEach(() => hooks.limitTail(TAIL));
afterEach(() => hooks.limitTail());
// Past the live tail, so the cached copy sheds its first frames.
const FRAMES = 40;

// Frame `index`: its index in its first bytes.
function numbered(index: number): Uint8Array {
	const payload = new Uint8Array(PAYLOAD);
	new DataView(payload.buffer).setUint32(0, index);
	return payload;
}

function number(payload: Uint8Array): number {
	return new DataView(payload.buffer, payload.byteOffset, payload.byteLength).getUint32(0);
}

function write(group: GroupProducer, index: number): void {
	group.writeFrame({ payload: numbered(index), timestamp: Timestamp.unscaled(group.start) });
}

// A track whose live group 0 holds frames 0 through `frames - 1`, past its tail.
function live(info: InfoInit = {}, frames = FRAMES): { track: TrackProducer; group: GroupProducer } {
	const track = new TrackProducer("data", { maxAge: null, ...info });
	const group = track.appendGroup({ payload: numbered(0), timestamp: Timestamp.unscaled(0n) });
	for (let index = 1; index < frames; index++) write(group, index);
	return { track, group };
}

// A reader of every group from 0, with no budget.
function history(track: TrackProducer) {
	return track.subscribe(withMax({ ranges: [{ start: 0n }], delay: { max: null } }));
}

// The next fill `requests` asks for.
async function nextFill(requests: Requests): Promise<FillGroups> {
	return defined(await requests.requestedFill());
}

async function readIndex(group: GroupConsumer): Promise<number> {
	const frame = defined(await group.readFrameIndex());
	expect(number(frame.payload)).toBe(frame.index);
	return frame.index;
}

// A late joiner replays the live group from frame 0 on a flight, hands over to the live copy once
// within reach of it, and the flight then has no rider left, so its handler stops serving it.
test("flights: a late joiner replays a shed group and hands over to the live copy", async () => {
	const { track, group } = live();
	const requests = track.requests();
	const reader = history(track);
	const late = defined(await reader.recvGroup());
	expect(late.start).toBe(0n);

	const reading = late.readFrameIndex();
	const fill = await nextFill(requests);
	expect([fill.start, fill.end, fill.frameStart(fill.start)]).toEqual([0n, 1n, 0]);
	const flight = defined(fill.accept(0n));
	fill.close();
	// The rider boarded as the handler accepted, so the flight is wanted before its first frame.
	expect(flight.demand().wanted.peek()).toBe(true);
	write(flight, 0);
	expect(number(defined(await reading).payload)).toBe(0);

	let handedOver: number | undefined;
	for (let index = 1; index < FRAMES; index++) {
		if (handedOver === undefined) write(flight, index);
		expect(await readIndex(late)).toBe(index);
		if (handedOver === undefined && !flight.demand().wanted.peek()) handedOver = index;
	}
	// It left the flight once the live copy held its frame within half the tail.
	expect(defined(handedOver)).toBeGreaterThan(FRAMES - 17);
	expect(handedOver).toBeLessThan(FRAMES);
	// The rest comes live.
	write(group, FRAMES);
	expect(await readIndex(late)).toBe(FRAMES);
	group.finish();
	expect(await late.readFrame()).toBeUndefined();
	expect(await late.closed).toBeNull();

	reader.close();
	requests.close();
	track.close();
});

// Readers that board before a handler answers share its one flight, and one boarding once it is
// answered rides it too, while it is within reach of the flight's newest frame.
test("flights: joiners within reach share one flight", async () => {
	const { track } = live();
	const requests = track.requests();
	const readers = [history(track), history(track)];
	const groups = await Promise.all(readers.map(async (reader) => defined(await reader.recvGroup())));
	const reads = groups.map((group) => group.readFrameIndex());
	const fill = await nextFill(requests);
	const flight = defined(fill.accept(0n));
	fill.close();
	for (let index = 0; index < 4; index++) write(flight, index);
	expect((await Promise.all(reads)).map((frame) => frame?.index)).toEqual([0, 0]);

	const third = history(track);
	const late = defined(await third.recvGroup());
	expect(await readIndex(late)).toBe(0);
	expect(await readIndex(late)).toBe(1);
	// No second fill was asked.
	const another = requests.requestedFill();
	expect(await Promise.race([another.then(() => "asked"), yieldNow().then(() => "none")])).toBe("none");

	for (const reader of [...readers, third]) reader.close();
	requests.close();
	track.close();
	await another;
});

// A rider that falls the flight's tail behind its newest frame is shed from it as from any copy,
// and boards a new flight from its own frame rather than failing.
test("flights: a rider shed by its flight boards a new one", async () => {
	const { track } = live();
	const requests = track.requests();
	const reader = history(track);
	const slow = defined(await reader.recvGroup());
	const first = slow.readFrameIndex();
	const fill = await nextFill(requests);
	const flight = defined(fill.accept(0n));
	fill.close();
	write(flight, 0);
	write(flight, 1);
	expect((await first)?.index).toBe(0);
	expect(await readIndex(slow)).toBe(1);
	// The flight runs past its tail while the rider stalls at frame 2.
	for (let index = 2; index < FRAMES; index++) write(flight, index);

	const next = slow.readFrameIndex();
	const again = await nextFill(requests);
	expect([again.start, again.frameStart(again.start)]).toEqual([0n, 2]);
	expect(again.frameStart(1n)).toBe(0);
	const second = defined(again.accept(again.start));
	again.close();
	expect(hooks.groupOffset(second)).toBe(2);
	write(second, 2);
	expect(number(defined(await next).payload)).toBe(2);

	reader.close();
	requests.close();
	track.close();
});

// A compressed group's later frames build on the ones before, so its flight starts at frame 0 and
// its rider skips ahead to its own frame. A plain group's flight starts at the rider's frame.
test.each([
	["plain", undefined, 5],
	["compressed", "deflate", 0],
] as const)("flights: a %s flight starts where its rider can read from", async (_, compression, start) => {
	const track = new TrackProducer("data", { maxAge: null, compression });
	const group = track.appendGroup({ payload: numbered(0), timestamp: Timestamp.unscaled(0n) });
	const requests = track.requests();
	const reader = history(track);
	const behind = defined(await reader.recvGroup());
	for (let index = 1; index < 5; index++) write(group, index);
	for (let index = 0; index < 5; index++) expect(await readIndex(behind)).toBe(index);
	for (let index = 5; index < FRAMES; index++) write(group, index);

	const next = behind.readFrameIndex();
	const fill = await nextFill(requests);
	expect(fill.frameStart(fill.start)).toBe(start);
	const flight = defined(fill.accept(fill.start));
	fill.close();
	for (let index = start; index < 7; index++) write(flight, index);
	expect((await next)?.index).toBe(5);
	expect(await readIndex(behind)).toBe(6);

	reader.close();
	requests.close();
	track.close();
});

// A flight its handler refuses as too old fails its rider Old; any other refusal, a drop, or a
// handler closing unanswered leaves the shed, Evicted, as does a track with no handler. Either way
// the shed stands, so a track opted into refresh asks its publisher for a new group.
test.each(["old", "refused", "dropped", "unanswered", "none"] as const)(
	"flights: a flight that never comes fails its rider (%p)",
	async (kind) => {
		const { track } = live({ refresh: { ratio: 0 } });
		const requests = kind === "none" ? undefined : track.requests();
		const reader = history(track);
		const late = defined(await reader.recvGroup());
		const reading = late.readFrame();
		if (requests) {
			const fill = await nextFill(requests);
			if (kind === "old") fill.refuseGroups(0n, 1n, new StreamError(StreamCode.Old));
			if (kind === "refused") fill.refuseGroups(0n, 1n, new Error("archive offline"));
			if (kind === "dropped") fill.dropGroups(0n, 1n);
			fill.close();
		}
		await expect(reading).rejects.toMatchObject({ code: kind === "old" ? StreamCode.Old : StreamCode.Evicted });
		expect(hooks.demandAsked(track.demand()).peek()).toBe(1n);
		reader.close();
		requests?.close();
		track.close();
	},
);

// A flight a relay accepted before its upstream answered, which then fails before bringing the
// rider's frame, is the refusal it was: Old stands, anything else leaves the shed and asks for a
// new group, as the Rust `flight_failed` maps it.
test.each(["old", "failed"] as const)(
	"flights: a flight failing before its rider's frame refuses it (%p)",
	async (kind) => {
		const { track } = live({ refresh: { ratio: 0 } });
		const requests = track.requests();
		const reader = history(track);
		const late = defined(await reader.recvGroup());
		const reading = late.readFrame();
		const fill = await nextFill(requests);
		const flight = defined(fill.accept(fill.start));
		fill.close();
		hooks.abortGroup(flight, new StreamError(kind === "old" ? StreamCode.Old : StreamCode.NotFound));
		await expect(reading).rejects.toMatchObject({ code: kind === "old" ? StreamCode.Old : StreamCode.Evicted });
		expect(hooks.demandAsked(track.demand()).peek()).toBe(kind === "old" ? undefined : 1n);
		reader.close();
		requests.close();
		track.close();
	},
);

// With no handler to fly it, a handed-out group whose copy shed its front has failed already, so a
// publisher reports it as the hole it is rather than handing it out.
test("flights: a shed group with no handler is failed when handed out", async () => {
	const { track } = live();
	const reader = history(track);
	const late = defined(await reader.recvGroup());
	expect(late.closed.peek()).toMatchObject({ code: StreamCode.Evicted });
	reader.close();
	track.close();
});

// A reader waiting on a flight is stalled like one waiting on frames, so its budget gives up on it
// once the live edge moves past, as the Rust `poll_boarding` judges the wait.
test("flights: a rider's budget gives up on a flight that never comes", async () => {
	const clock = manual();
	try {
		clock.jump(Duration.millis(10_000));
		const track = new TrackProducer("data", { timescale: Timescale.MILLI, maxAge: Duration.millis(5000) });
		const group = track.appendGroup({ payload: numbered(0), timestamp: Timestamp.fromMillis(0) });
		for (let index = 1; index < FRAMES; index++)
			group.writeFrame({ payload: numbered(index), timestamp: Timestamp.fromMillis(0) });
		const requests = track.requests();
		const reader = track.subscribe();
		const late = defined(await reader.recvGroup());
		const reading = late.readFrame();
		const fill = await nextFill(requests);
		expect(fill.isWanted(0n)).toBe(true);
		// The edge moves on past the group the rider waits on.
		clock.jump(Duration.millis(1000));
		track.writeFrame({ payload: numbered(0), timestamp: Timestamp.fromMillis(1000) });
		await expect(reading).rejects.toMatchObject({ code: StreamCode.Old });
		// It left the flight, which nobody waits on now.
		expect(fill.isWanted(0n)).toBe(false);
		fill.close();
		reader.close();
		requests.close();
		track.close();
	} finally {
	}
});

// A flight its handler writes from frame 0 for a rider at a later frame never buffers the frames
// before the rider's, so writing them past the flight's tail sheds no rider whose frame it holds.
test.each([
	["plain", undefined, 35],
	["compressed", "deflate", 0],
	["received compressed", "deflate", 0],
] as const)(
	"flights: a %s flight keeps its rider when resuming more than a tail into the group",
	async (kind, compression, start) => {
		const track = new TrackProducer("data", { maxAge: null, compression });
		const group = track.appendGroup({ payload: numbered(0), timestamp: Timestamp.unscaled(0n) });
		const requests = track.requests();
		const reader = history(track);
		const behind = defined(await reader.recvGroup());
		expect(await readIndex(behind)).toBe(0);
		for (let index = 1; index < 35; index++) {
			write(group, index);
			expect(await readIndex(behind)).toBe(index);
		}
		for (let index = 35; index < 80; index++) write(group, index);

		const next = behind.readFrameIndex();
		const fill = await nextFill(requests);
		expect(fill.frameStart(fill.start)).toBe(start);
		// Only compressed flights must replay the prefix before the rider reads.
		const flight = defined(fill.accept(0n));
		fill.close();
		const encoder = new Encoder();
		for (let index = start; index < 40; index++) {
			if (kind !== "received compressed") {
				write(flight, index);
				continue;
			}
			const payload = numbered(index);
			const slice = { payload: encoder.frame(payload), timestamp: Timestamp.unscaled(flight.start) };
			hooks.writeGroupFrame(flight, slice, payload.length);
		}
		expect(number(defined(await next).payload)).toBe(35);
		expect(await readIndex(behind)).toBe(36);
		// No second flight was asked.
		const another = requests.requestedFill();
		expect(await Promise.race([another.then(() => "asked"), yieldNow().then(() => "none")])).toBe("none");

		reader.close();
		requests.close();
		track.close();
		await another;
	},
);

// A finished group the cache reclaims while its reader still has frames to read is no clean end:
// the reader reads the rest on a flight rather than seeing the group end short.
test("flights: a finished group the cache reclaims mid-read reads its rest on a flight", async () => {
	const clock = manual();
	try {
		const track = new TrackProducer("data", { maxAge: null });
		const requests = track.requests();
		const reader = history(track);
		const group = track.appendGroup({ payload: numbered(0), timestamp: Timestamp.unscaled(0n) });
		write(group, 1);
		group.finish();
		const held = defined(await reader.recvGroup());
		expect(await readIndex(held)).toBe(0);

		// Idle past the cache window, then a newer group's write reclaims it.
		clock.jump(DEFAULT_EXPIRY.saturatingAdd(Duration.millis(200)));
		track.appendGroup({ payload: numbered(0), timestamp: Timestamp.unscaled(1n) });

		const reading = held.readFrameIndex();
		const fill = await nextFill(requests);
		expect([fill.start, fill.frameStart(fill.start)]).toEqual([0n, 1]);
		const flight = defined(fill.accept(fill.start));
		fill.close();
		write(flight, 1);
		flight.finish();
		expect((await reading)?.index).toBe(1);
		expect(await held.readFrame()).toBeUndefined();
		expect(await held.closed).toBeNull();

		reader.close();
		requests.close();
		track.close();
	} finally {
	}
});

// A reader that gives up while it waits on a flight withdraws it, so its handler stops.
test("flights: a rider leaving before the answer withdraws the flight", async () => {
	const { track } = live();
	const requests = track.requests();
	const reader = history(track);
	const late = defined(await reader.recvGroup());
	const reading = late.readFrame();
	const fill = await nextFill(requests);
	expect(fill.isWanted(0n)).toBe(true);
	late.close();
	expect(await reading).toBeUndefined();
	expect(fill.isWanted(0n)).toBe(false);
	fill.close();
	reader.close();
	requests.close();
	track.close();
});

// A seeded generator, so a failing interleaving replays.
function prng(seed: number): () => number {
	let state = seed >>> 0;
	return () => {
		state = (state + 0x6d2b79f5) >>> 0;
		let t = state;
		t = Math.imul(t ^ (t >>> 15), t | 1);
		t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
		return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
	};
}

async function idle(turns: number): Promise<void> {
	for (let turn = 0; turn < turns; turn++) await yieldNow();
}

// Readers at random paces against a live group far past its tail, with an archive serving every
// flight from its rider's frame as fast as it can, unpaced: however often a rider falls off a
// flight, boards another, or hands over to the live copy, each reads every frame once, in order,
// and ends cleanly with the group. A differential check of the cases above against the archive.
test.each([1, 2, 3, 4, 5, 6])("flights: every rider reads the whole group in order (seed %p)", async (seed) => {
	const random = prng(seed);
	const total = 80;
	const track = new TrackProducer("data", { maxAge: null });
	const group = track.appendGroup({ payload: numbered(0), timestamp: Timestamp.unscaled(0n) });
	let written = 1;
	const requests = track.requests();
	let fills = 0;
	const serving = (async () => {
		for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill()) {
			fills++;
			const start = fill.frameStart(fill.start);
			const flight = fill.accept(fill.start);
			fill.close();
			if (!flight) continue;
			void (async () => {
				for (let index = start; flight.demand().wanted.peek(); ) {
					if (index === total) {
						flight.finish();
						return;
					}
					if (index < written) write(flight, index++);
					await idle(1 + Math.floor(random() * 3));
				}
				flight.abort();
			})();
		}
	})();

	const readers = Array.from({ length: 4 }, () => history(track));
	const reads = readers.map(async (reader, rider) => {
		// Two readers join late, past what the live copy still holds.
		if (rider >= 2) await idle(400 * rider);
		const late = defined(await reader.recvGroup());
		const got: number[] = [];
		for (let frame = await late.readFrameIndex(); frame; frame = await late.readFrameIndex()) {
			expect(number(frame.payload)).toBe(frame.index);
			got.push(frame.index);
			await idle(Math.floor(random() * 6 * (rider + 1)));
		}
		expect(await late.closed).toBeNull();
		return got;
	});
	for (; written < total; written++) {
		write(group, written);
		await idle(1 + Math.floor(random() * 4));
	}
	group.finish();

	const want = Array.from({ length: total }, (_, index) => index);
	for (const got of await Promise.all(reads)) expect(got).toEqual(want);
	expect(fills).toBeGreaterThan(0);
	for (const reader of readers) reader.close();
	requests.close();
	track.close();
	await serving;
});

test.each([true, false])("flights: reclaim during an open frame (stream %p)", async (stream) => {
	const clock = manual();
	const { track, group } = live({}, 1);
	const requests = track.requests();
	const reader = history(track);
	const held = defined(await reader.recvGroup());
	expect(await readIndex(held)).toBe(0);
	const timestamp = Timestamp.unscaled(0n);
	const open = group.createFrame({ size: 4, timestamp });
	open.write(new Uint8Array([1, 2]));
	const frame = stream ? defined(await held.nextFrame()) : undefined;
	if (frame) expect(await frame.readChunk()).toEqual(new Uint8Array([1, 2]));
	const read = frame ? frame.readChunk() : held.readFrame().then((f) => f?.payload);
	track.appendGroup({ payload: numbered(0), timestamp: Timestamp.unscaled(1n) });
	clock.jump(DEFAULT_EXPIRY.saturatingAdd(Duration.millis(200)));
	track.appendGroup({ payload: numbered(0), timestamp: Timestamp.unscaled(2n) });
	const fill = await nextFill(requests);
	expect(fill.frameStart(0n)).toBe(1);
	const flight = defined(fill.accept(0n));
	fill.close();
	const payload = new Uint8Array([1, 2, 3, 4]);
	flight.writeFrame({ payload, timestamp });
	write(flight, 2);
	flight.finish();
	expect(await read).toEqual(stream ? payload.subarray(2) : payload);
	expect(await readIndex(held)).toBe(2);
	expect(await held.readFrame()).toBeUndefined();
	reader.close();
	requests.close();
	track.close();
});

test("a reader without a fill handler loses only the frame it fell behind in", async () => {
	// A frame streams in 1 MiB segments whatever the tail, so this one runs past the real tail.
	hooks.limitTail();
	const MIB = 1024 * 1024;
	const { track, group } = live({}, 1);
	const sub = history(track);
	const reader = defined(await sub.recvGroup());
	await reader.readFrame();
	const open = group.createFrame({ size: FRAMES * MIB, timestamp: Timestamp.unscaled(0n) });
	const frame = defined(await reader.nextFrame());
	for (let i = 0; i < FRAMES; i++) open.write(new Uint8Array(MIB));
	await expect(frame.readChunk()).rejects.toMatchObject({ code: StreamCode.Evicted });
	open.finish();
	write(group, 2);
	expect(number(defined(await reader.readFrame()).payload)).toBe(2);
	group.finish();
	reader.close();
	sub.close();
	track.close();
});
