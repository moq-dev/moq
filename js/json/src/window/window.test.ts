import { afterEach, beforeEach, expect, spyOn, test } from "bun:test";
import { type Installed, yieldNow } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Errors as NetError, StreamCode, Time, type Timed, Track } from "@moq/net";
import * as z from "zod/mini";
import { hooks } from "../../../net/src/internal.ts";
import { key, resetKeys } from "../key.test-util.ts";
import { Consumer } from "./consumer.ts";
import { Decoder, Encoder, type Event, Producer, type Span } from "./index.ts";

let installed: Installed;
beforeEach(() => {
	installed = new Manual().install();
});
afterEach(() => {
	installed.close();
});

beforeEach(resetKeys);

type Rec = { n: number };

/**
 * A producer and a consumer that reads after every edit.
 *
 * Polling as the publisher goes is what "keeping up" means: a consumer left until the end is a whole
 * group behind, and the default subscription abandons a group as soon as a newer one exists, so it
 * would resume at the newest header instead of reading the rolls in between.
 */
class Live {
	producer: Producer<Rec>;
	consumer: Consumer<Rec>;
	events: Event<Rec>[] = [];
	#next?: Promise<Timed<Event<Rec>> | undefined>;

	constructor(config: { ops?: boolean; compression?: Track.Compression; checkpointRecords?: number } = {}) {
		const { compression, ...producer } = config;
		const track = new Track.Producer("test", { compression });
		this.producer = new Producer<Rec>({ track, ...producer });
		this.consumer = new Consumer<Rec>({ track });
	}

	async push(n: number): Promise<void> {
		this.producer.push({ n }, key());
		await this.read();
	}

	async pop(count: number): Promise<void> {
		this.producer.pop(count, key());
		await this.read();
	}

	// Drain whatever is decodable right now. Keep the pending read when the timer wins, since an
	// abandoned `next()` would still consume a later event with nobody left to observe its result.
	async read(): Promise<void> {
		for (;;) {
			const idle = Symbol("idle");
			this.#next ??= this.consumer.next();
			const event = await Promise.race([this.#next, yieldNow().then((): typeof idle => idle)]);
			if (event === idle || event === undefined) return;
			this.#next = undefined;
			this.events.push(event.value);
		}
	}

	async finish(): Promise<Event<Rec>[]> {
		this.producer.finish();
		await this.read();
		return this.events;
	}
}

function delivered(event: Event<Rec>): number[] {
	if ("push" in event) return [event.push.index];
	if ("checkpoint" in event) return event.checkpoint.records.map((_, i) => event.checkpoint.index + i);
	return [];
}
const span = ({ start, end }: Span): number[] => Array.from({ length: end - start }, (_, i) => start + i);

test("push and pop round-trip", async () => {
	const live = new Live();
	await live.push(0);
	await live.push(1);
	await live.pop(1);
	await live.push(2);

	expect(await live.finish()).toEqual([
		{ checkpoint: { index: 0, records: [{ n: 0 }] } },
		{ push: { index: 1, value: { n: 1 } } },
		{ pop: { start: 0, end: 1 } },
		{ push: { index: 2, value: { n: 2 } } },
	]);
});

test("a cut is invisible to the consumer", async () => {
	const live = new Live();
	await live.push(0);
	live.producer.cut();
	live.producer.cut();
	await live.push(1);

	expect(await live.finish()).toEqual([
		{ checkpoint: { index: 0, records: [{ n: 0 }] } },
		{ push: { index: 1, value: { n: 1 } } },
	]);
});

test("reset makes the next edit a header", () => {
	const encoder = new Encoder<Rec>({});
	encoder.push({ n: 0 }).commit();
	expect(encoder.push({ n: 1 }).keyframe).toBe(false);

	encoder.reset();
	expect(encoder.push({ n: 2 }).keyframe).toBe(true);
});

test("overlapping consumer reads take turns", async () => {
	const track = new Track.Producer("test", {});
	const consumer = new Consumer<Rec>({ track });
	const producer = new Producer<Rec>({ track });
	const first = consumer.next();
	const second = consumer.next();
	const third = consumer.next();

	producer.push({ n: 0 }, key());
	producer.push({ n: 1 }, key());
	producer.finish();
	expect((await first)?.value).toEqual({ checkpoint: { index: 0, records: [{ n: 0 }] } });
	expect((await second)?.value).toEqual({ push: { index: 1, value: { n: 1 } } });
	expect(await third).toBeUndefined();
});

test("writes after finish are rejected before encoding", () => {
	const track = new Track.Producer("test", {});
	const producer = new Producer<number>({ track });
	producer.push(1, key());
	producer.finish();

	expect(() => producer.push(2, key())).toThrow("track is closed");
	expect(() => producer.pop(1, key())).toThrow("track is closed");
	expect(producer.window).toEqual([1]);
});

test("a popped record is never restated", async () => {
	// Ops disabled, so every single edit is its own group restating the whole window.
	const live = new Live({ ops: false });
	await live.push(0);
	await live.push(1);
	await live.pop(1);
	await live.push(2);

	// Every edit restates the window, yet a record already delivered is never pushed twice. That is
	// the property an append-only log cannot provide.
	expect(await live.finish()).toEqual([
		{ checkpoint: { index: 0, records: [{ n: 0 }] } },
		{ push: { index: 1, value: { n: 1 } } },
		{ pop: { start: 0, end: 1 } },
		{ push: { index: 2, value: { n: 2 } } },
	]);
});

test("bounded checkpoints keep a following consumer contiguous", async () => {
	const live = new Live({ ops: false, checkpointRecords: 2 });
	for (let n = 0; n < 6; n++) await live.push(n);

	expect(live.producer.offset).toBe(0);
	expect(live.producer.window).toEqual([{ n: 4 }, { n: 5 }]);
	const events = await live.finish();
	expect(events.flatMap(delivered)).toEqual([0, 1, 2, 3, 4, 5]);
	expect(events.some((event) => "skip" in event)).toBeFalse();
});

test("a late consumer skips to the bounded checkpoint", () => {
	const encoder = new Encoder<Rec>({ ops: false, checkpointRecords: 2 });
	let latest: Uint8Array | undefined;
	for (let n = 0; n < 5; n++) {
		const frame = encoder.push({ n });
		latest = frame.payload;
		frame.commit();
	}

	const decoder = new Decoder<Rec>();
	decoder.group().decode(latest as Uint8Array);
	expect([decoder.next(), decoder.next(), decoder.next()]).toEqual([
		{ skip: { start: 0, end: 3 } },
		{ checkpoint: { index: 3, records: [{ n: 3 }, { n: 4 }] } },
		undefined,
	]);
});

test("pops cross the omitted checkpoint prefix", () => {
	const encoder = new Encoder<Rec>({ checkpointRecords: 2 });
	for (let n = 0; n < 5; n++) encoder.push({ n }).commit();
	expect(encoder.offset).toBe(0);
	expect(encoder.end).toBe(5);
	expect(encoder.window).toEqual([{ n: 3 }, { n: 4 }]);

	encoder.pop(2)?.commit();
	expect(encoder.offset).toBe(2);
	expect(encoder.end).toBe(5);
	expect(encoder.window).toEqual([{ n: 3 }, { n: 4 }]);

	encoder.pop(2)?.commit();
	expect(encoder.offset).toBe(4);
	expect(encoder.end).toBe(5);
	expect(encoder.window).toEqual([{ n: 4 }]);
});

test("rolling is invisible to the consumer", async () => {
	// The same edits, framed two ways: one group for everything, versus a roll per edit.
	const edits = async (ops: boolean) => {
		const live = new Live({ ops });
		for (let n = 0; n < 6; n++) {
			await live.push(n);
			if (n >= 3) await live.pop(1);
		}
		return live.finish();
	};

	expect(await edits(true)).toEqual(await edits(false));
});

test("compressed round-trip across rolls", async () => {
	const live = new Live({ compression: "deflate" });
	for (let n = 0; n < 40; n++) {
		await live.push(n);
		if (n >= 10) await live.pop(1);
		if (n % 7 === 6) live.producer.cut();
	}

	// Every roll opens a fresh group; every record still arrives exactly once, in order.
	expect((await live.finish()).flatMap(delivered)).toEqual(Array.from({ length: 40 }, (_, n) => n));
});

// The frame count and first-frame time of each group in a finished track, undefined when scale-less.
async function groups(track: Track.Producer): Promise<[number, number | undefined][]> {
	const ordered = track.subscribe({ ranges: [{}] }).ordered();
	const out: [number, number | undefined][] = [];
	for (let group = await ordered.nextGroup(); group; group = await ordered.nextGroup()) {
		const first = await group.readFrame();
		let frames = first ? 1 : 0;
		while ((await group.readFrame()) !== undefined) frames++;
		out.push([frames, first?.timestamp.scale === undefined ? undefined : first.timestamp.asMillis()]);
	}
	return out;
}

// Let the producer see a demand change, which the signal delivers in a microtask.
async function settle(): Promise<void> {
	await new Promise<void>((resolve) => queueMicrotask(resolve));
}

test("a joiner over the ratio gets a fresh header", async () => {
	// A 35-byte header and 16-byte pushes: two pushes stay under a ratio of 1, three cross it.
	for (const [pushes, layout] of [
		[2, [3]],
		[3, [4, 1]],
	] as const) {
		const track = new Track.Producer("test", { refresh: { ratio: 1 }, maxAge: null });
		const producer = new Producer<Rec>({ track });
		producer.push({ n: 1000 }, key());
		for (let n = 0; n < pushes; n++) producer.push({ n }, key());

		const joiner = track.subscribe();
		await settle();
		producer.finish();
		joiner.close();

		expect((await groups(track)).map(([frames]) => frames)).toEqual([...layout]);
	}
});

test("a window refresh starts one tick after the newest edit", async () => {
	const track = new Track.Producer("test", {
		timescale: Time.Timescale.MILLI,
		refresh: { ratio: 0 },
		maxAge: null,
	});
	const producer = new Producer<Rec>({ track });
	producer.push({ n: 0 }, Time.Timestamp.fromMillis(10));
	producer.push({ n: 1 }, Time.Timestamp.fromMillis(20));
	producer.pop(1, Time.Timestamp.fromMillis(30));

	const joiner = track.subscribe();
	await settle();
	producer.finish();
	joiner.close();

	// The restated header opens just past the newest timestamp written, and carries the window as it stands.
	expect(await groups(track)).toEqual([
		[3, 10],
		[1, 31],
	]);
	const consumer = new Consumer<Rec>({ track });
	const event = await consumer.next();
	expect(event?.value).toEqual({ checkpoint: { index: 1, records: [{ n: 1 }] } });
	expect(event?.at?.as(Time.Timescale.MILLI)).toBe(31);
});

// An op may carry its group's start, but a new group must start past it, so a refresh whose newest
// timestamp is still the group's own start waits for a later edit, then restates the window there. (Mirrors the Rust
// `a_refresh_after_older_edits_waits_for_a_later_one`.)
test("a window refresh after an older edit waits for a later one", async () => {
	const track = new Track.Producer("test", {
		timescale: Time.Timescale.MILLI,
		refresh: { ratio: 0 },
		maxAge: null,
	});
	const producer = new Producer<Rec>({ track });
	producer.push({ n: 0 }, Time.Timestamp.fromMillis(30));
	// Ops may carry their group's start.
	producer.push({ n: 1 }, Time.Timestamp.fromMillis(30));

	const joiner = track.subscribe();
	await settle();
	// No group may share the open group's start.
	expect(track.largest()?.group).toBe(30n);

	producer.push({ n: 2 }, Time.Timestamp.fromMillis(40));
	producer.finish();
	joiner.close();

	// The later edit rides as an op in the open group, and the refresh restates the window after it.
	expect(await groups(track)).toEqual([
		[3, 30],
		[1, 41],
	]);
});

// Mirrors the snapshot producer: nobody awaits a refresh, so its failure stops publishing, releasing
// the track so a reader waiting for the next group ends, and later edits and the finish report it.
test("a failed window refresh releases the track and reports its cause", async () => {
	const track = new Track.Producer("test", {
		timescale: Time.Timescale.MILLI,
		refresh: { ratio: 0 },
		maxAge: null,
	});
	const producer = new Producer<Rec>({ track });
	producer.push({ n: 0 }, Time.Timestamp.fromMillis(10));
	producer.push({ n: 1 }, Time.Timestamp.fromMillis(20));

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
	expect(track.closed.peek()).toBeInstanceOf(NetError.Dropped);
	expect(() => producer.push({ n: 2 }, Time.Timestamp.fromMillis(30))).toThrow(failure);
	expect(() => producer.pop(1, Time.Timestamp.fromMillis(30))).toThrow(failure);
	expect(() => producer.finish()).toThrow(failure);
	joiner.close();
});

test("a window refresh needs a ratio", async () => {
	const track = new Track.Producer("test", {});
	const producer = new Producer<Rec>({ track });
	for (let n = 0; n < 4; n++) producer.push({ n }, key());

	const joiner = track.subscribe();
	await settle();
	producer.finish();
	joiner.close();

	expect((await groups(track)).map(([frames]) => frames)).toEqual([4]);
});

test("snapshot restates the window in a header", () => {
	const encoder = new Encoder<Rec>({ checkpointRecords: 2 });
	for (let n = 0; n < 3; n++) encoder.push({ n }).commit();
	encoder.pop(1)?.commit();

	const frame = encoder.snapshot();
	expect(frame.keyframe).toBe(true);
	frame.commit();
	expect(new TextDecoder().decode(frame.payload)).toBe('{"offset":1,"records":[{"n":1},{"n":2}]}');

	// A restatement changes nothing, and the next edit rides as an op against it.
	expect(encoder.window).toEqual([{ n: 1 }, { n: 2 }]);
	expect(encoder.push({ n: 3 }).keyframe).toBe(false);
});

test("the window slides", async () => {
	const track = new Track.Producer("test", {});
	const producer = new Producer<Rec>({ track });
	for (let n = 0; n < 5; n++) {
		producer.push({ n }, key());
		if (n >= 2) producer.pop(1, key());
	}

	expect(producer.offset).toBe(3);
	expect(producer.window).toEqual([{ n: 3 }, { n: 4 }]);
});

test("a pop is clamped to the window", async () => {
	const live = new Live();
	await live.push(0);
	await live.pop(9);
	await live.push(1);

	expect(await live.finish()).toEqual([
		{ checkpoint: { index: 0, records: [{ n: 0 }] } },
		{ pop: { start: 0, end: 1 } },
		{ push: { index: 1, value: { n: 1 } } },
	]);
});

test("an empty pop writes nothing", async () => {
	const track = new Track.Producer("test", {});
	const producer = new Producer<Rec>({ track });
	producer.pop(5, key());
	producer.finish();

	// Nothing was ever pushed, so there is nothing to drop and no group to publish.
});

test("a lagging consumer is told what it missed", async () => {
	// Ops disabled, so every edit rolls: a reader that stops polling really does lose groups.
	const track = new Track.Producer("test", {});
	const producer = new Producer<Rec>({ track, ops: false });
	const live = new Live();
	live.producer = producer;
	live.consumer = new Consumer<Rec>({ track });

	await live.push(0);
	await live.push(1);
	expect(live.events).toEqual([
		{ checkpoint: { index: 0, records: [{ n: 0 }] } },
		{ push: { index: 1, value: { n: 1 } } },
	]);

	// The consumer stops reading while the window slides past everything it holds.
	for (let n = 2; n < 8; n++) {
		producer.push({ n }, key());
		producer.pop(1, key());
	}
	live.consumer.update({ ranges: [{ start: track.largest()?.group }] });
	const events = await live.finish();

	const skipped = events.flatMap((e) => ("skip" in e ? span(e.skip) : []));
	expect(skipped.length).toBeGreaterThan(0);
	expect(skipped[0]).toBe(2);

	// Every index is still accounted for exactly once, in order.
	const reported = events.flatMap((e) => ("skip" in e ? span(e.skip) : delivered(e)));
	expect(reported).toEqual([0, 1, 2, 3, 4, 5, 6, 7]);
});

// A failed group is that group's gap, whatever it failed with, including a publisher's own abort.
test("consumer resumes at a checkpoint after losing a group", async () => {
	for (const error of [
		new NetError.TooFarBehind(),
		new NetError.Stream(StreamCode.Old),
		new NetError.Stream(StreamCode.Internal),
		new Error("cut"),
	]) {
		const track = new Track.Producer("test", { timescale: Time.Timescale.MILLI });
		const consumer = new Consumer<Rec>({ track });
		const encoder = new Encoder<Rec>({ ops: false });

		let frame = encoder.push({ n: 0 });
		let group = track.appendGroup({ payload: frame.payload, timestamp: Time.Timestamp.fromMillis(1) });
		frame.commit();
		expect((await consumer.next())?.value).toEqual({ checkpoint: { index: 0, records: [{ n: 0 }] } });
		hooks.abortGroup(group, error);

		frame = encoder.push({ n: 1 });
		group = track.appendGroup({ payload: frame.payload, timestamp: Time.Timestamp.fromMillis(2) });
		frame.commit();
		group.finish();
		track.finish();
		track.close();

		expect((await consumer.next())?.value).toEqual({ push: { index: 1, value: { n: 1 } } });
		expect(await consumer.next()).toBeUndefined();
	}
});

// A refused frame costs its group, so no later op in it is misnumbered: the next header restates
// what was missed, at the publisher's indices.
test("consumer resumes at a checkpoint after a refused frame", async () => {
	const header = '{"offset":0,"records":["A"]}';
	const warn = spyOn(console, "warn");
	try {
		for (const { frames, before } of [
			// A repeated key, malformed JSON, and an op that cannot apply.
			{ frames: [header, '{"push":{"a":1,"a":2}}', '{"push":"B"}'], before: 1 },
			{ frames: [header, '{"push":', '{"push":"B"}'], before: 1 },
			{ frames: [header, '{"pop":2}', '{"push":"B"}'], before: 1 },
			// A refused header leaves a later header-shaped frame unread too.
			{ frames: ['{"offset":0,"offset":0,"records":[]}', '{"offset":7,"records":["B"]}'], before: 0 },
		]) {
			warn.mockClear();
			const refused = new Promise<void>((resolve) => warn.mockImplementation(() => resolve()));
			const track = new Track.Producer("test", { timescale: Time.Timescale.MILLI });
			const consumer = new Consumer<string>({ track });
			let at = 0;
			const write = (payloads: string[]) => {
				const [first, ...rest] = payloads.map((payload) => ({
					payload: new TextEncoder().encode(payload),
					timestamp: Time.Timestamp.fromMillis(at++),
				}));
				if (!first) throw new Error("a group has a header");
				const group = track.appendGroup(first);
				for (const frame of rest) group.writeFrame(frame);
				group.finish();
			};

			const events: Event<string>[] = [];
			write(frames);
			for (let i = 0; i < before; i++) {
				const event = await consumer.next();
				if (event) events.push(event.value);
			}
			// Reads the refused frame before the next group exists.
			const next = consumer.next();
			await Promise.race([refused, next]);

			write(['{"offset":0,"records":["A","X","B"]}', '{"push":"C"}']);
			track.finish();
			const event = await next;
			if (event) events.push(event.value);
			for await (const event of consumer) events.push(event.value);

			expect(events).toEqual([
				...(before ? [{ checkpoint: { index: 0, records: ["A"] } }] : []),
				{ checkpoint: { index: before, records: ["A", "X", "B"].slice(before) } },
				{ push: { index: 3, value: "C" } },
			]);
			expect(consumer.range).toEqual({ start: 0, end: 4 });
			expect(warn).toHaveBeenCalledTimes(1);
		}
	} finally {
		warn.mockRestore();
	}
});

test("a fresh consumer adopts the current offset", async () => {
	const track = new Track.Producer("test", {});
	const producer = new Producer<Rec>({ track, ops: false });
	for (let n = 0; n < 5; n++) producer.push({ n }, key());
	producer.pop(3, key());

	const consumer = new Consumer<Rec>({ track });
	producer.finish();
	const events: Event<Rec>[] = [];
	for await (const event of consumer) events.push(event.value);

	expect(events).toEqual([{ checkpoint: { index: 3, records: [{ n: 3 }, { n: 4 }] } }]);
});

test("a large gap is one skip event", () => {
	const decoder = new Decoder<unknown>();
	decoder.group().decode(new TextEncoder().encode('{"offset":0,"records":[]}'));
	decoder.group().decode(new TextEncoder().encode(`{"offset":${Number.MAX_SAFE_INTEGER},"records":[]}`));

	expect(decoder.next()).toEqual({ skip: { start: 0, end: Number.MAX_SAFE_INTEGER } });
	expect(decoder.next()).toBeUndefined();
});

test("indices must fit the shared safe integer range", () => {
	let decoder = new Decoder<unknown>();
	expect(() => decoder.group().decode(new TextEncoder().encode('{"offset":9007199254740992,"records":[]}'))).toThrow(
		"nonnegative safe integer",
	);

	decoder = new Decoder<unknown>();
	const group = decoder.group();
	group.decode(new TextEncoder().encode(`{"offset":${Number.MAX_SAFE_INTEGER},"records":[]}`));
	expect(() => group.decode(new TextEncoder().encode('{"push":null}'))).toThrow("safe integer range");
});

test("a checkpoint cannot start before the window", () => {
	const decoder = new Decoder<unknown>();
	expect(() => decoder.group().decode(new TextEncoder().encode('{"offset":2,"start":1,"records":[]}'))).toThrow(
		"checkpoint starts before",
	);
});

test("every group requires a header", () => {
	const decoder = new Decoder<unknown>();
	decoder.group().decode(new TextEncoder().encode('{"offset":0,"records":[]}'));

	expect(() => decoder.group().decode(new TextEncoder().encode('{"push":null}'))).toThrow("window header records");
});

test("a header is only valid as frame zero", () => {
	const decoder = new Decoder<unknown>();
	const group = decoder.group();
	group.decode(new TextEncoder().encode('{"offset":0,"records":[]}'));

	expect(() => group.decode(new TextEncoder().encode('{"offset":0,"records":[]}'))).toThrow("exactly one operation");
});

test("an old group cannot decode after a new one starts", () => {
	const decoder = new Decoder<unknown>();
	const old = decoder.group();
	decoder.group();

	expect(() => old.decode(new TextEncoder().encode('{"offset":0,"records":[]}'))).toThrow("stale window group");
});

test("pop counts are nonnegative safe integers", () => {
	const encoder = new Encoder<unknown>();
	for (const count of [-1, 0.5, Number.NaN, Number.POSITIVE_INFINITY]) {
		expect(() => encoder.pop(count)).toThrow("pop count must be a nonnegative safe integer");
	}
	expect(encoder.offset).toBe(0);
	expect(encoder.window).toEqual([]);
});

test("an op that would evict the header rolls first", () => {
	const encoder = new Encoder<string>({ ops: true });
	// Charged about twice their size, for the compressed slice a track may keep beside each.
	const first = "a".repeat(8 * 1024 * 1024);
	const next = "b".repeat(7 * 1024 * 1024);

	let frame = encoder.push(first);
	expect(frame.keyframe).toBeTrue();
	frame.commit();

	frame = encoder.push(next);
	expect(frame.keyframe).toBeFalse();
	frame.commit();

	const popped = encoder.pop(1);
	if (!popped) throw new Error("expected a pop frame");
	frame = popped;
	expect(frame.keyframe).toBeFalse();
	frame.commit();

	frame = encoder.push(next);
	expect(frame.keyframe).toBeTrue();
	frame.commit();
});

test("a header larger than the group cache is rejected", () => {
	const encoder = new Encoder<string>();

	expect(() => encoder.push("x".repeat(32 * 1024 * 1024))).toThrow(NetError.FrameTooLarge);
	expect(encoder.window).toEqual([]);

	const frame = encoder.push("ok");
	expect(frame.keyframe).toBeTrue();
});

test("an uncommitted edit leaves the window unchanged", () => {
	const encoder = new Encoder<number>();

	const abandoned = encoder.push(1);
	expect(encoder.window).toEqual([]);

	const frame = encoder.push(2);
	expect(frame.keyframe).toBeTrue();
	frame.commit();
	expect(encoder.window).toEqual([2]);

	abandoned.commit();
	expect(encoder.window).toEqual([2]);

	const popped = encoder.pop(1);
	if (!popped) throw new Error("expected a pop frame");
	const next = encoder.push(3);
	expect(next.keyframe).toBeTrue();
	next.commit();
	popped.commit();
	expect(encoder.window).toEqual([2, 3]);
});

test("edits keep their timestamps, and a scale-less edit its group's key", async () => {
	for (const at of [Time.Timestamp.unscaled(3n), Time.Timestamp.fromMillis(1_000)]) {
		const track = new Track.Producer("test", at.scale ? { timescale: Time.Timescale.MILLI } : {});
		const producer = new Producer<Rec>({ track });
		producer.push({ n: 0 }, at);
		producer.pop(1, at.scale ? at : Time.Timestamp.unscaled(4n));
		producer.finish();

		// A scale-less header opens its group at its key, and an op carries that key.
		const group = await track.subscribe().ordered().nextGroup();
		for (let i = 0; i < 2; i++) expect((await group?.readFrame())?.timestamp).toEqual(at);
	}
});

test("events carry their frame's timestamp, and a header's restated records get the header's", async () => {
	const at = (ms: number) => Time.Timestamp.fromMillis(ms);
	const millis = (event: Timed<Event<Rec>> | undefined) => event?.at?.as(Time.Timescale.MILLI);
	const track = new Track.Producer("test", { timescale: Time.Timescale.MILLI });
	const live = new Consumer<Rec>({ track });
	const producer = new Producer<Rec>({ track });

	producer.push({ n: 1 }, at(100));
	producer.push({ n: 2 }, at(200));
	producer.pop(1, at(300));
	for (const [value, ms] of [
		[{ checkpoint: { index: 0, records: [{ n: 1 }] } }, 100],
		[{ push: { index: 1, value: { n: 2 } } }, 200],
		[{ pop: { start: 0, end: 1 } }, 300],
	] satisfies [Event<Rec>, number][]) {
		const event = await live.next();
		expect(event?.value).toEqual(value);
		expect(millis(event)).toBe(ms);
	}

	// A reader joining at a later group learns of the retained record from its header.
	producer.cut();
	producer.push({ n: 3 }, at(400));
	const late = new Consumer<Rec>({ track });
	producer.finish();
	const events: Timed<Event<Rec>>[] = [];
	for await (const event of late) events.push(event);
	expect(events.map((event) => event.value)).toEqual([{ checkpoint: { index: 1, records: [{ n: 2 }, { n: 3 }] } }]);
	expect(events.map(millis)).toEqual([400]);
});

test("events on a scale-less track carry their keys", async () => {
	const track = new Track.Producer("test", {});
	const consumer = new Consumer<Rec>({ track });
	const producer = new Producer<Rec>({ track });
	producer.push({ n: 0 }, key());
	producer.pop(1, key());
	producer.finish();

	const events: Timed<Event<Rec>>[] = [];
	for await (const event of consumer) events.push(event);
	expect(events.length).toBe(2);
	expect(events.every((event) => event.at.scale === undefined)).toBeTrue();
});

test("a finished window still reads but takes no edit", () => {
	const producer = new Producer<Rec>({ track: new Track.Producer("test", {}) });
	producer.push({ n: 1 }, key());
	producer.finish();
	expect(producer.window).toEqual([{ n: 1 }]);
	expect(producer.offset).toBe(0);
	expect(producer.range).toEqual({ start: 0, end: 1 });
	expect(() => producer.push({ n: 2 }, key())).toThrow("track is closed");
});

test("range spans the oldest record to the next, on every layer", async () => {
	const track = new Track.Producer("test", {});
	const consumer = new Consumer<Rec>({ track });
	const producer = new Producer<Rec>({ track });
	for (let n = 0; n < 3; n++) producer.push({ n }, key());
	producer.pop(1, key());
	expect(producer.range).toEqual({ start: 1, end: 3 });
	expect(producer.end).toBe(3);

	// Four events: a checkpoint, two pushes and a pop, after which the consumer has decoded every frame.
	for (let i = 0; i < 4; i++) await consumer.next();
	expect(consumer.range).toEqual({ start: 1, end: 3 });
	expect(consumer.end).toBe(3);
});

test("a record failing the consumer's schema rejects its read and every later one", async () => {
	const track = new Track.Producer("test", {});
	const consumer = new Consumer({ track, schema: z.object({ n: z.number() }) });
	const producer = new Producer<unknown>({ track });
	producer.push({ n: 0 }, key());
	producer.push({ n: "one" }, key());
	producer.push({ n: 2 }, key());
	expect((await consumer.next())?.value).toEqual({ checkpoint: { index: 0, records: [{ n: 0 }] } });
	await expect(consumer.next()).rejects.toThrow();
	// The rejected record is consumed, so delivering index 2 would leave a gap a later pop covers.
	await expect(consumer.next()).rejects.toThrow();
});

test("a producer's schema validates and transforms each record before it joins the window", async () => {
	const schema = z.object({ n: z.number() });
	const track = new Track.Producer("test", {});
	const consumer = new Consumer({ track, schema });
	const producer = new Producer<unknown>({ track, schema });
	producer.push({ n: 0, extra: true }, key());
	expect(() => producer.push({ n: "one" }, key())).toThrow();
	expect(producer.window).toEqual([{ n: 0 }]);
	producer.push({ n: 1 }, key());
	expect((await consumer.next())?.value).toEqual({ checkpoint: { index: 0, records: [{ n: 0 }] } });
	expect((await consumer.next())?.value).toEqual({ push: { index: 1, value: { n: 1 } } });
});

test("a checkpoint validates and transforms only unseen records on delivery", () => {
	const parsed: unknown[] = [];
	const decoder = new Decoder({
		schema: {
			parse(value) {
				parsed.push(value);
				return String(value);
			},
		},
	});
	decoder.group().decode(new TextEncoder().encode('{"offset":0,"records":[0]}'));
	decoder.group().decode(new TextEncoder().encode('{"offset":0,"records":[0,1,2]}'));
	expect(parsed).toEqual([]);
	expect(decoder.next()).toEqual({ checkpoint: { index: 0, records: ["0"] } });
	expect(parsed).toEqual([0]);
	expect(decoder.next()).toEqual({ checkpoint: { index: 1, records: ["1", "2"] } });
	expect(parsed).toEqual([0, 1, 2]);
	expect(decoder.next()).toBeUndefined();
});

test("a decoder takes no frame after a schema failure", () => {
	const decoder = new Decoder({ schema: z.object({ n: z.number() }) });
	const group = decoder.group();
	group.decode(new TextEncoder().encode('{"offset":0,"records":[{"n":0},{"n":"one"}]}'));
	expect(() => decoder.next()).toThrow();
	expect(() => group.decode(new TextEncoder().encode('{"push":{"n":2}}'))).toThrow();
	expect(() => decoder.next()).toThrow();
});

test("closing a consumer ends a pending read", async () => {
	const track = new Track.Producer("test", {});
	const consumer = new Consumer<Rec>({ track });
	const next = consumer.next();
	consumer.close();
	expect(await next).toBeUndefined();
	expect(await consumer.next()).toBeUndefined();
	consumer.close();
});

test("closing a consumer after the track fails still ends a pending read", async () => {
	const track = new Track.Producer("test", {});
	const consumer = new Consumer<Rec>({ track });
	const next = consumer.next();
	track.close();
	consumer.close();
	expect(await next).toBeUndefined();
});

test("closing a consumer while a buffered record is in flight ends the read", async () => {
	const track = new Track.Producer("test", {});
	const consumer = new Consumer<Rec>({ track });
	const producer = new Producer<Rec>({ track });
	producer.push({ n: 0 }, key());
	producer.push({ n: 1 }, key());
	expect((await consumer.next())?.value).toEqual({ checkpoint: { index: 0, records: [{ n: 0 }] } });
	const next = consumer.next();
	// Lands after the record is decoded but before the read settles.
	queueMicrotask(() => queueMicrotask(() => consumer.close()));
	expect(await next).toBeUndefined();
});
