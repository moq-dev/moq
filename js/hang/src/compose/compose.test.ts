import { expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import * as Moq from "@moq/net";
import * as z from "zod/mini";
import { EscapingBroadcast } from "../catalog/root.ts";
import { defined } from "../defined.test-util.ts";
import {
	type Compose,
	ComposeSchema,
	Consumer,
	checkResolvable,
	decode,
	encode,
	isCompose,
	type Layout,
	Producer,
	selectLayout,
	TRACK,
	trackInfo,
	UnsupportedVersion,
	Untimed,
} from "./index.ts";

const fixture = async <T>(url: URL) => (await Bun.file(url).json()) as T;

interface ParityCase {
	name: string;
	base: string;
	compose: unknown;
	refused?: "malformed" | "version" | "escaping";
	canonical?: unknown;
	sources?: string[];
	layouts?: number;
}

interface SelectCase {
	name: string;
	canvases: [number, number][];
	viewport: [number, number] | null;
	index: number | null;
}

interface PatchCase {
	name: string;
	frames: unknown[];
	states: unknown[];
	refused?: ParityCase["refused"];
}

// The refusal kind the shared fixtures name for an error; anything else is a bug, so it is rethrown.
function refusal(err: unknown): ParityCase["refused"] {
	if (err instanceof UnsupportedVersion) return "version";
	if (err instanceof EscapingBroadcast) return "escaping";
	if (err instanceof z.core.$ZodError) return "malformed";
	throw err;
}

// The corpus rs/hang also loads: both languages accept, normalize, and refuse the same states.
for (const c of await fixture<ParityCase[]>(
	new URL("../../../../rs/hang/fixtures/compose-parity.json", import.meta.url),
)) {
	test(`shared parity fixture: ${c.name}`, () => {
		let compose: Compose;
		try {
			compose = checkResolvable(decode(c.compose), Moq.Path.from(c.base));
		} catch (err) {
			expect(c.refused).toBe(refusal(err));
			return;
		}
		expect(c.refused).toBeUndefined();
		// Rust's BTreeMap order, so the lists compare as recorded.
		expect(Object.keys(compose.sources).sort()).toEqual(c.sources ?? []);
		expect(compose.layouts).toHaveLength(c.layouts ?? 0);
		expect(encode(compose)).toEqual(c.canonical ?? c.compose);
	});
}

const size = ([width, height]: [number, number]) => ({ width, height });

for (const c of await fixture<SelectCase[]>(
	new URL("../../../../rs/hang/fixtures/compose-select.json", import.meta.url),
)) {
	test(`shared selection fixture: ${c.name}`, () => {
		const layouts = c.canvases.map((canvas): Layout => ({ canvas: size(canvas), pictures: [] }));
		expect(selectLayout(layouts, c.viewport ? size(c.viewport) : undefined)).toBe(c.index ?? undefined);
	});
}

test("near-tie fixtures defeat float comparison", () => {
	const fit = ([w, h]: [number, number]) => Math.min(w, h) / Math.max(w, h);
	const max = 0xffff_ffff;
	expect(fit([max, max - 1])).toBe(fit([max - 1, max - 2]));
});

test("selection refuses a viewport that is not a positive 32-bit size", () => {
	const layouts: Layout[] = [{ canvas: { width: 16, height: 9 }, pictures: [] }];
	for (const viewport of [
		{ width: 0, height: 1 },
		{ width: 1, height: -1 },
		{ width: 1.5, height: 1 },
		{ width: 0x1_0000_0000, height: 1 },
		{ width: Number.NaN, height: 1 },
	]) {
		expect(() => selectLayout(layouts, viewport)).toThrow(RangeError);
	}
});

test("encoding refuses what decoding refuses", () => {
	const rect = { x: 0, y: 0, width: 1, height: 1 };
	const ghost = ComposeSchema.parse({
		start: 0,
		layouts: [{ canvas: { width: 16, height: 9 }, pictures: [{ source: "ghost", rect }] }],
	});
	expect(() => encode(ghost)).toThrow(z.core.$ZodError);
	expect(encode(ComposeSchema.parse({ start: 0 }))).toEqual({ version: 1, start: 0 });
	expect(encode({ ...ComposeSchema.parse({ start: 0 }), layouts: [] })).toEqual({ version: 1, start: 0 });
});

test("the suffix names only the final segment", () => {
	expect(isCompose(Moq.Path.from("room/show.compose"))).toBe(true);
	expect(isCompose(Moq.Path.from("room.compose/show"))).toBe(false);
	expect(isCompose(Moq.Path.from("room/show.hang"))).toBe(false);
});

const micros = (value: number) => Moq.Time.Timestamp.fromMicros(value);

// Raw frames, written as any publisher might, read back through the typed reader.
for (const c of await fixture<PatchCase[]>(
	new URL("../../../../rs/hang/fixtures/compose-patch.json", import.meta.url),
)) {
	test(`shared patch fixture: ${c.name}`, async () => {
		const broadcast = new Moq.Broadcast.Producer();
		const track = defined(broadcast.createTrack(TRACK, trackInfo()));
		const states = new Consumer(broadcast.consume(), { delay: Duration.secs(30) });
		const frames = c.frames.map((frame, index) => ({
			payload: new TextEncoder().encode(JSON.stringify(frame)),
			timestamp: micros(1_000_000 + index * 100_000),
		}));
		const group = track.appendGroup(defined(frames[0]));
		for (const frame of frames.slice(1)) group.writeFrame(frame);
		group.finish();
		track.finish();

		for (const [index, expected] of c.states.entries()) {
			const state = defined(await states.next());
			expect(state.at.asMicros()).toBe(1_000_000 + index * 100_000);
			expect(encode(state.value)).toEqual(expected);
		}
		if (c.refused) {
			const read = states.next();
			await expect(read).rejects.toBeInstanceOf(Error);
			expect(refusal(await read.catch((err: unknown) => err))).toBe(c.refused);
		} else {
			expect(c.states).toHaveLength(c.frames.length);
			expect(await states.next()).toBeUndefined();
		}
		states.close();
		broadcast.close();
	});
}

test("the producer writes what the consumer reads", async () => {
	const broadcast = new Moq.Broadcast.Producer();
	const track = defined(broadcast.createTrack(TRACK, trackInfo()));
	const consumer = new Consumer(broadcast.consume(), { delay: Duration.secs(30) });
	const producer = new Producer(track);
	const guest = { broadcast: "guest.hang", sound: { gain: 0.5, delay: 20_000 } };
	producer.update(ComposeSchema.parse({ start: 0, sources: { guest } }), micros(10));
	producer.update(ComposeSchema.parse({ start: 0, sources: { guest: { ...guest, offset: -2_000 } } }), micros(20));
	// A refused state writes nothing, and the next valid one still reads whole.
	const picture = { source: "ghost", rect: { x: 0, y: 0, width: 1, height: 1 } };
	const layouts = [{ canvas: { width: 16, height: 9 }, pictures: [picture] }];
	expect(() => producer.update(ComposeSchema.parse({ start: 0, sources: { guest }, layouts }), micros(25))).toThrow(
		z.core.$ZodError,
	);
	producer.update(ComposeSchema.parse({ start: 0, sources: { guest: { ...guest, offset: 5 } } }), micros(30));
	const read: [number, number][] = [];
	for await (const state of consumer) {
		read.push([state.at.asMicros(), state.value.sources.guest?.offset ?? Number.NaN]);
		expect(state.value.sources.guest?.sound?.delay.asMillis()).toBe(20);
		if (read.length === 3) break;
	}
	expect(read).toEqual([
		[10, 0],
		[20, -2_000],
		[30, 5],
	]);
	consumer.close();
	producer.finish();
	broadcast.close();
});

test("closing settles a pending read", async () => {
	const broadcast = new Moq.Broadcast.Producer();
	const track = defined(broadcast.createTrack(TRACK, trackInfo()));
	const consumer = new Consumer(broadcast.consume(), { delay: Duration.ZERO });
	const read = consumer.next();
	consumer.close();
	expect(await read).toBeUndefined();
	const producer = new Producer(track);
	producer.close();
	broadcast.close();
});

test("closing before the track's info arrives settles pending and later reads", async () => {
	// The publisher never answers, so the track's info is still unknown when the viewer leaves.
	const broadcast = new Moq.Broadcast.Producer();
	const consumer = new Consumer(broadcast.consume(), { delay: Duration.ZERO });
	const read = consumer.next();
	consumer.close();
	expect(await read).toBeUndefined();
	expect(await consumer.next()).toBeUndefined();
	broadcast.close();
});

test("closing settles reads even when the track's info is already known", async () => {
	// Untimed, so a read that consulted the cached info after close would throw instead.
	const broadcast = new Moq.Broadcast.Producer();
	defined(broadcast.createTrack(TRACK, { ...trackInfo(), timescale: null }));
	const consumer = new Consumer(broadcast.consume(), { delay: Duration.ZERO });
	consumer.close();
	expect(await consumer.next()).toBeUndefined();
	expect(await consumer.next()).toBeUndefined();
	broadcast.close();
});

test("start encodes at the transport's exact microsecond", () => {
	const start = Moq.Time.Timestamp.fromNanos(10_000_000_002_000);
	expect(encode({ ...ComposeSchema.parse({ start: 0 }), start })).toEqual({ version: 1, start: 10_000_000_002 });
});

test("selection refuses an invalid viewport even without layouts", () => {
	expect(() => selectLayout([], { width: 0, height: 1 })).toThrow(RangeError);
});

test("untimed tracks fail loudly", async () => {
	const broadcast = new Moq.Broadcast.Producer();
	const track = defined(broadcast.createTrack(TRACK, { ...trackInfo(), timescale: null }));
	expect(() => new Producer(track)).toThrow(Untimed);
	// Refused from the track's info, before any frame arrives.
	const consumer = new Consumer(broadcast.consume(), { delay: Duration.ZERO });
	await expect(consumer.next()).rejects.toBeInstanceOf(Untimed);
	consumer.close();
	broadcast.close();
});
