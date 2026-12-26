import { afterEach, beforeEach, expect, test } from "bun:test";
import { Duration, type Installed } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { ProtocolViolation } from "../error.ts";
import { NO_MAX_DELAY } from "../internal.ts";
import { GRACE, grace } from "../ledger.ts";
import * as Path from "../path.ts";
import { Reader, Writer } from "../stream.ts";
import type { Range } from "../track.ts";
import { RESERVED } from "../util/key.ts";
import { rangeBudget, rangesOf, wireSpan } from "../window.ts";
import { MAX_MESSAGE_SIZE } from "./message.ts";
import {
	decodeSubscribeResponse,
	encodeSubscribeResponse,
	givenUp,
	groupPolicy,
	inclusiveGroupEnd,
	LiveRanges,
	legacyStart,
	liveAnchor,
	type Policy,
	positionFrames,
	positionStops,
	type Retune,
	rangeBounds,
	rangeSize,
	requestedPlaced,
	requestedRange,
	requestedRanges,
	Subscribe,
	SubscribeDrop,
	SubscribeEnd,
	SubscribeOk,
	SubscribeOld,
	type SubscribeResponse,
	SubscribeSkip,
	SubscribeStart,
	SubscribeUpdate,
	spanOf,
	subscriptionPolicy,
	toWireRanges,
	type WireRange,
	withPolicy,
} from "./subscribe.ts";

let installed: Installed;
beforeEach(() => {
	installed = new Manual().install();
});
afterEach(() => {
	installed.close();
});

/** A retune of a live join's max alone, at the default policy. */
const max = (max: number | null): Retune => ({ priority: 0, order: "descending", max });

import { Version } from "./version.ts";

function concat(chunks: Uint8Array[]): Uint8Array {
	const total = chunks.reduce((sum, c) => sum + c.byteLength, 0);
	const out = new Uint8Array(total);
	let offset = 0;
	for (const c of chunks) {
		out.set(c, offset);
		offset += c.byteLength;
	}
	return out;
}

async function encode(version: Version, resp: SubscribeResponse): Promise<Uint8Array> {
	const written: Uint8Array[] = [];
	const writer = new Writer(
		new WritableStream<Uint8Array>({ write: (chunk) => void written.push(new Uint8Array(chunk)) }),
		version,
	);
	await encodeSubscribeResponse(writer, resp, version);
	writer.close();
	await writer.closed;
	return concat(written);
}

async function responseRoundtrip(version: Version, resp: SubscribeResponse): Promise<SubscribeResponse> {
	const reader = new Reader(undefined, await encode(version, resp), version);
	return decodeSubscribeResponse(reader, version);
}

async function encodeSubscribe(msg: Subscribe): Promise<void> {
	const writer = new Writer(new WritableStream<Uint8Array>(), Version.DRAFT_06);
	try {
		await msg.encode(writer, Version.DRAFT_06);
	} finally {
		writer.close();
	}
}

async function encodeMessage(
	version: Version,
	message: { encode(writer: Writer, version: Version): Promise<void> },
): Promise<Uint8Array> {
	const written: Uint8Array[] = [];
	const writer = new Writer(
		new WritableStream<Uint8Array>({ write: (chunk) => void written.push(new Uint8Array(chunk)) }),
		version,
	);
	await message.encode(writer, version);
	writer.close();
	await writer.closed;
	return concat(written);
}

test("SubscribeOk round-trips priority/groups on draft-04", async () => {
	const got = await responseRoundtrip(Version.DRAFT_04, {
		ok: new SubscribeOk({ priority: 7, maxDelay: 250, startGroup: 3n }),
	});
	expect("ok" in got).toBe(true);
	if (!("ok" in got)) throw new Error("expected ok");
	expect(got.ok.priority).toBe(7);
	expect(got.ok.startGroup).toBe(3n);
});

test("Subscribe round-trips every option including startGroup 0", async () => {
	const message = new Subscribe({
		id: 4n,
		broadcast: Path.from("test"),
		track: "video",
		priority: 7,
		maxDelay: 250,
		startGroup: 0n,
		endGroup: 9n,
	});
	// Lite-06 carries the raw floor, and a floor of 0 with no frame offset is the same
	// absence of a constraint as no floor at all, so it canonicalizes to undefined.
	const got = await Subscribe.decode(
		new Reader(undefined, await encodeMessage(Version.DRAFT_06, message), Version.DRAFT_06),
		Version.DRAFT_06,
	);
	expect(got.priority).toBe(7);
	expect(got.maxDelay).toBe(250);
	expect(got.startGroup).toBeUndefined();
	expect(got.endGroup).toBe(9n);

	// Group 0 stays named when a Frame Start qualifies it: a subscription can resume
	// partway through group 0 (a catalog never leaves it).
	message.startFrame = 4;
	const resumed = await Subscribe.decode(
		new Reader(undefined, await encodeMessage(Version.DRAFT_06, message), Version.DRAFT_06),
		Version.DRAFT_06,
	);
	expect(resumed.startGroup).toBe(0n);
	expect(resumed.startFrame).toBe(4);
	message.startFrame = 0;

	// A pre-06 wire encodes an explicit group 0 as sequence + 1, so it round-trips.
	// Omitting the floor is still the latest group, not group 0.
	const explicit = await Subscribe.decode(
		new Reader(undefined, await encodeMessage(Version.DRAFT_05, message), Version.DRAFT_05),
		Version.DRAFT_05,
	);
	expect(explicit.startGroup).toBe(0n);
	expect(explicit.endGroup).toBe(9n);
	const absent = await Subscribe.decode(
		new Reader(
			undefined,
			await encodeMessage(Version.DRAFT_05, new Subscribe({ ...message, startGroup: undefined })),
			Version.DRAFT_05,
		),
		Version.DRAFT_05,
	);
	expect(absent.startGroup).toBeUndefined();
});

test("SubscribeUpdate round-trips every option including startGroup 0", async () => {
	const message = new SubscribeUpdate({
		priority: 8,
		maxDelay: 500,
		startGroup: 0n,
		endGroup: 12n,
	});
	const got = await SubscribeUpdate.decode(
		new Reader(undefined, await encodeMessage(Version.DRAFT_06, message), Version.DRAFT_06),
		Version.DRAFT_06,
	);
	expect(got.priority).toBe(8);
	expect(got.maxDelay).toBe(500);
	expect(got.startGroup).toBeUndefined();
	expect(got.endGroup).toBe(12n);

	// The same pre-06 encoding as SUBSCRIBE: explicit group 0 round-trips, and an
	// omitted floor stays omitted.
	const explicit = await SubscribeUpdate.decode(
		new Reader(undefined, await encodeMessage(Version.DRAFT_05, message), Version.DRAFT_05),
		Version.DRAFT_05,
	);
	expect(explicit.startGroup).toBe(0n);
	expect(explicit.endGroup).toBe(12n);
	const absent = await SubscribeUpdate.decode(
		new Reader(
			undefined,
			await encodeMessage(Version.DRAFT_05, new SubscribeUpdate({ ...message, startGroup: undefined })),
			Version.DRAFT_05,
		),
		Version.DRAFT_05,
	);
	expect(absent.startGroup).toBeUndefined();
});

test("lite-07 carries the span as its only range, exclusive at the end", async () => {
	const message = new Subscribe({
		id: 1n,
		broadcast: Path.from("test"),
		track: "video",
		priority: 0,
		startGroup: 3n,
		startFrame: 2,
		endGroup: 9n,
		endFrame: 4,
	});
	const decode = async (msg: Subscribe) =>
		Subscribe.decode(
			new Reader(undefined, await encodeMessage(Version.DRAFT_07, msg), Version.DRAFT_07),
			Version.DRAFT_07,
		);
	// A range ends only at a group: a slice of one is a FETCH.
	await expect(encodeMessage(Version.DRAFT_07, message)).rejects.toThrow("frame bounds not supported");
	await expect(encodeMessage(Version.DRAFT_07, new Subscribe({ ...message, startFrame: 0 }))).rejects.toThrow(
		"frame bounds not supported",
	);
	// It starts partway through one as a Position.
	const resumed = await decode(new Subscribe({ ...message, endFrame: undefined }));
	expect([resumed.startGroup, resumed.startFrame, resumed.ranges]).toEqual([
		3n,
		2,
		[{ start: { absolute: 3n, frame: 2 }, end: { time: 9n } }],
	]);
	const whole = await decode(new Subscribe({ ...message, startFrame: 0, endFrame: undefined }));
	expect([whole.startGroup, whole.startFrame, whole.endGroup, whole.endFrame]).toEqual([3n, 0, 9n, undefined]);
	const open = await decode(
		new Subscribe({ ...message, startGroup: undefined, startFrame: 0, endGroup: undefined, endFrame: undefined }),
	);
	expect([open.startGroup, open.endGroup]).toEqual([undefined, undefined]);
});

test("a lite-07 list decodes its time anchors and starts with none", async () => {
	// No Range ID to retire, the ranges it adds, each at priority 0 and descending (`P`), no range
	// to retune, and an absent wanted group.
	const P = [0x80, 0];
	const update = async (ranges: number[]) => {
		const body = [0, ...ranges, 0, 0];
		const got = await SubscribeUpdate.decode(
			new Reader(undefined, new Uint8Array([body.length, ...body]), Version.DRAFT_07),
			Version.DRAFT_07,
		);
		return { ...got, ...spanOf(Version.DRAFT_07, got.ranges ?? []) };
	};

	// Type 1 is a time, both ends inclusive, and type 0 none. A time names the group it keys, so
	// the span covers it, and the model reads it as the same time, the end inclusive.
	const timed = await update([2, ...P, 1, 40, 1, 90, ...P, 0, 0]);
	expect(timed.ranges).toEqual([{ start: { time: 40n }, end: { time: 90n } }, {}]);
	expect([timed.startGroup, timed.endGroup]).toEqual([undefined, undefined]);
	expect(requestedRanges(timed)).toEqual([{ start: 40n, end: 90n }, {}]);
	const bounded = await update([1, ...P, 1, 40, 1, 90]);
	expect([bounded.startGroup, bounded.endGroup]).toEqual([40n, 90n]);

	// One ending before its start covers no group there, and keeps its place.
	const reversed = await update([1, ...P, 1, 5, 1, 3]);
	expect(requestedRanges(reversed)).toEqual([{ start: 5n, end: 3n }]);

	// A time past what a JS number holds exactly reads at full width.
	const far = 1n << 60n;
	const wide = new SubscribeUpdate({ priority: 0, ranges: [{ start: { time: far } }] });
	const got = await SubscribeUpdate.decode(
		new Reader(undefined, await encodeMessage(Version.DRAFT_07, wide), Version.DRAFT_07),
		Version.DRAFT_07,
	);
	expect(got.ranges).toEqual([{ start: { time: far } }]);
	expect(requestedRanges({ ...got, startFrame: 0 })).toEqual([{ start: far }]);

	// An update may add no range, retiring some or none.
	expect((await update([0])).ranges).toEqual([]);
	// Type 3 is a live join's deprecated min age then its max, each plus one, 0 for none, which only a
	// start may carry. A deployed 0.22 peer may send any min age, of which only 0 ms says anything.
	for (const [min, latest] of [
		[0, false],
		[1, true],
		[2, false],
		[8, false],
	] as const) {
		expect((await update([1, ...P, 3, min, 0, 0])).ranges).toEqual([{ start: { live: { latest, max: null } } }]);
		expect((await update([1, ...P, 3, min, 5, 0])).ranges).toEqual([{ start: { live: { latest, max: 4 } } }]);
	}
	await expect(update([1, ...P, 0, 3, 7, 0])).rejects.toThrow(ProtocolViolation);
	// Type 4 is a placed join's group, a frame that may be 0, then its max as type 3 carries it,
	// which only a start may carry either.
	expect((await update([1, ...P, 4, 9, 0, 5, 0])).ranges).toEqual([
		{ start: { joined: { absolute: 9n, frame: 0, max: 4 } } },
	]);
	await expect(update([1, ...P, 0, 4, 9, 0, 0])).rejects.toThrow(ProtocolViolation);
	// Position at frame 0 is valid as both start and end (exact group match / exclusive group end).
	expect((await update([1, ...P, 2, 0, 0, 0])).ranges).toEqual([{ start: { absolute: 0n, frame: 0 } }]);
	expect((await update([1, ...P, 1, 0, 2, 7, 0])).ranges).toEqual([
		{ start: { time: 0n }, end: { absolute: 7n, frame: 0 } },
	]);
	expect((await update([1, ...P, 1, 0, 2, 7, 4])).ranges).toEqual([
		{ start: { time: 0n }, end: { absolute: 7n, frame: 4 } },
	]);
	// Any other type is a violation.
	await expect(update([1, ...P, 5, 0, 0])).rejects.toThrow(ProtocolViolation);
	await expect(update([1, ...P, 0, 5, 0])).rejects.toThrow(ProtocolViolation);
});

// A placed live join rides as type 4: its group, a frame that may be 0, then its max age as a live
// start carries it. Only a start, and only lite-07: an older wire refuses it for the caller to carry
// as a start first. Mirrors the Rust `a_joined_start_roundtrips_on_lite07`.
test("a joined start round-trips on lite-07", async () => {
	const version = Version.DRAFT_07;
	const joined = (absolute: bigint, frame: number, max: number | null): WireRange => ({
		start: { joined: { absolute, frame, max } },
		end: { time: 9_000n },
	});
	const props = { id: 1n, broadcast: Path.from("room"), track: "video", priority: 3 };
	for (const range of [joined(1_500n, 0, null), joined(1_500n, 3, 0), joined(0n, 7, 250)]) {
		const subscribe = await encodeMessage(version, new Subscribe({ ...props, ranges: [range] }));
		expect((await Subscribe.decode(new Reader(undefined, subscribe, version), version)).ranges).toEqual([range]);
	}
	// The model rounds its max up to whole milliseconds, as a live start's.
	const join: Range = { start: { live: { min: null, max: Duration.micros(1500) } } };
	expect(toWireRanges([join, join], new Map([[1, 9n]]))).toEqual([
		{ start: liveAnchor(2) },
		{ start: { joined: { absolute: 9n, frame: 0, max: 2 } } },
	]);

	// The count, the range's priority and order, the type, group, frame, and max age plus one, then
	// the end's type and time, 251 and 9000 each in two bytes, then a payload `Meta`.
	const buf = await encodeMessage(version, new Subscribe({ ...props, ranges: [joined(5n, 0, 250)] }));
	expect([...buf.slice(buf.length - 12)]).toEqual([1, 0x80, 0, 4, 5, 0, 0x80, 251, 1, 0xa3, 0x28, 0]);

	// An end can't be a join, placed or not.
	await expect(
		encodeMessage(version, new Subscribe({ ...props, ranges: [{ end: joined(5n, 0, null).start }] })),
	).rejects.toThrow();
});

// A placed join decodes as a live join under its max, placed at its group, its frame a Position's.
// Mirrors the Rust `a_joined_start_is_a_placed_live_join`.
test("a joined start is a placed live join", () => {
	const joined = (frame: number): WireRange[] => [{ start: { joined: { absolute: 5n, frame, max: 1_000 } } }];
	expect(requestedRanges({ startFrame: 0, ranges: joined(3) })).toEqual([
		{ start: { live: { min: null, max: Duration.secs(1) } } },
	]);
	expect(requestedPlaced({ startFrame: 0, ranges: joined(3) })).toEqual(new Map([[0, 5n]]));
	expect(rangeBounds(joined(3)[0])).toEqual([5n, undefined]);
	expect(positionFrames(joined(3))).toEqual(new Map([[5n, 3]]));
	// Frame 0 is the whole group.
	expect(positionFrames(joined(0))).toEqual(new Map());
});

// Before lite-07 one max age bounds a named start too, so it decodes as lite-07's Joined anchor
// does. Mirrors the Rust `a_legacy_start_with_a_max_age_is_a_placed_join`.
test("a legacy start with a max age is a placed join", () => {
	const legacy = legacyStart(Version.DRAFT_06, 2_000);
	const named = { startGroup: 5n, startFrame: 0 };
	const joined = { startFrame: 0, ranges: [{ start: { joined: { absolute: 5n, frame: 0, max: 2_000 } } }] };
	expect(requestedRanges(named, legacy)).toEqual(requestedRanges(joined));
	expect(requestedPlaced(named, legacy)).toEqual(requestedPlaced(joined));
	// With no max age, it is history.
	const history = legacyStart(Version.DRAFT_06, null);
	expect(requestedRanges(named, history)).toEqual([{ start: 5n }]);
	expect(requestedPlaced(named, history)).toEqual(new Map());
});

// No group has the reserved key, so a range placed there is empty and the model never holds the key.
// Mirrors the Rust `a_range_at_the_reserved_key_is_empty`.
test("a range at the reserved key is empty", () => {
	const empty = [{ start: 1n, end: 0n }];
	for (const frame of [0, 3]) {
		const at = { absolute: RESERVED, frame };
		for (const start of [at, { joined: { ...at, max: null } }, { time: RESERVED }]) {
			for (const end of [undefined, { absolute: RESERVED, frame: 5 }, { time: RESERVED }]) {
				const msg = { startFrame: 0, ranges: [{ start, end }] };
				expect(requestedRanges(msg)).toEqual(empty);
				expect(requestedPlaced(msg)).toEqual(new Map());
			}
		}
	}
	for (const version of Object.values(Version)) {
		for (const max of [null, 1_000]) {
			const named = { startGroup: RESERVED, startFrame: 0 };
			const legacy = legacyStart(version, max);
			expect(requestedRanges(named, legacy)).toEqual(empty);
			expect(requestedPlaced(named, legacy)).toEqual(new Map());
		}
	}
	// Stopping partway through the reserved group is stopping before it.
	expect(requestedRange({ end: { absolute: RESERVED, frame: 5 } })).toEqual({ end: RESERVED - 1n });
});

test("a lite-07 range may start partway through a group, which the span keeps", async () => {
	const position = { start: { absolute: 7n, frame: 4 } };
	const update = new SubscribeUpdate({ priority: 0, ranges: [position] });
	const bytes = await encodeMessage(Version.DRAFT_07, update);
	// One range: its priority and order, type 2, start 7, frame 4, then no end, no range to
	// retune, and an absent wanted group.
	expect(Array.from(bytes.slice(-9))).toEqual([1, 0x80, 0, 2, 7, 4, 0, 0, 0]);
	expect(rangeSize(position)).toBe(6);
	const got = await SubscribeUpdate.decode(new Reader(undefined, bytes, Version.DRAFT_07), Version.DRAFT_07);
	expect(got.ranges).toEqual([position]);
	const span = spanOf(Version.DRAFT_07, got.ranges ?? []);
	expect([span.startGroup, span.startFrame]).toEqual([7n, 4]);
	// Group 0 stays named when a frame qualifies it.
	const zero = spanOf(Version.DRAFT_07, [{ start: { absolute: 0n, frame: 2 } }]);
	expect([zero.startGroup, zero.startFrame]).toEqual([0n, 2]);
	// The model reads the group whole: the publisher cuts the frames.
	expect(requestedRanges(span)).toEqual([{ start: 7n }]);

	// Another range that may cover the group asks for it whole, since a group is delivered once.
	for (const other of [{ start: { time: 3n } }, {}, { end: { time: 9n } }]) {
		expect(spanOf(Version.DRAFT_07, [position, other]).startFrame).toBe(0);
	}
	expect(spanOf(Version.DRAFT_07, [position, { start: { time: 9n } }]).startFrame).toBe(4);
	// The span qualifies only its lowest start; the publisher reads every Position from the ranges.
	expect(spanOf(Version.DRAFT_07, [position, { start: { time: 1n }, end: { time: 3n } }]).startFrame).toBe(0);
	const disjoint = [{ start: { absolute: 7n, frame: 4 }, end: { time: 8n } }, { start: { absolute: 9n, frame: 2 } }];
	expect([...positionFrames(disjoint)]).toEqual([
		[7n, 4],
		[9n, 2],
	]);
	const overlapping = [{ start: { absolute: 7n, frame: 4 } }, { start: { absolute: 9n, frame: 2 } }];
	expect([...positionFrames(overlapping)]).toEqual([[7n, 4]]);
	// A Position range ending before its group covers nothing, so the group goes whole.
	expect([...positionFrames([{ start: { absolute: 7n, frame: 4 }, end: { time: 6n } }, {}])]).toEqual([]);

	// The sorted sweep keeps exactly what a scan of every range per Position keeps.
	let seed = 0x6672616d;
	const random = (n: number) => {
		seed = (seed * 1103515245 + 12345) % 2 ** 31;
		return seed % n;
	};
	for (let i = 0; i < 2000; i++) {
		const anchor = () => (random(3) === 0 ? undefined : { time: BigInt(random(8)) });
		const ranges: WireRange[] = [];
		for (let n = random(6); n > 0; n--) {
			const range: WireRange =
				random(3) === 0
					? { start: { absolute: BigInt(random(8)), frame: 1 + random(3) } }
					: { start: anchor() };
			if (random(5) < 3) range.end = { time: BigInt(random(8)) };
			ranges.push(range);
		}
		const scanned = new Map<bigint, number>();
		for (const range of ranges) {
			const start = range.start;
			if (start?.absolute === undefined || !start.frame) continue;
			const own = range.end?.absolute ?? (range.end?.time === undefined ? undefined : range.end.time + 1n);
			if (own !== undefined && own <= start.absolute) continue;
			let covering = 0;
			for (const other of ranges) {
				const from = other.start?.absolute ?? other.start?.time;
				const to = other.end?.absolute ?? (other.end?.time === undefined ? undefined : other.end.time + 1n);
				if ((from !== undefined && from > start.absolute) || (to !== undefined && to <= start.absolute))
					continue;
				covering++;
			}
			if (covering === 1) scanned.set(start.absolute, start.frame);
		}
		expect(positionFrames(ranges)).toEqual(scanned);
	}
});

test("a lite-07 range may end partway through a group, stopping it there", async () => {
	const position = { start: { time: 3n }, end: { absolute: 9n, frame: 2 } };
	const update = new SubscribeUpdate({ priority: 0, ranges: [position] });
	const bytes = await encodeMessage(Version.DRAFT_07, update);
	// Type 1, time 3, then type 2, start 9, frame 2, which it stops before, no live join to retune,
	// and an absent wanted group.
	expect(Array.from(bytes.slice(-7))).toEqual([1, 3, 2, 9, 2, 0, 0]);
	const got = await SubscribeUpdate.decode(new Reader(undefined, bytes, Version.DRAFT_07), Version.DRAFT_07);
	expect(got.ranges).toEqual([position]);
	// The model range includes group 9, and only the frames before frame 2 of it go out.
	expect(requestedRange(position)).toEqual({ start: 3n, end: 9n });
	// Each placed where it asks to start, at the oldest group without one.
	const stops = (ranges: WireRange[]) =>
		positionStops(
			ranges,
			ranges.map((range) => {
				const [start = 0n, end] = rangeBounds(range);
				return { start, end };
			}),
		);
	expect(stops([position])).toEqual(new Map([[9n, 2]]));
	// Another range covering group 9 asks for it whole, and one starting past it stops nothing.
	expect(stops([position, { start: { time: 9n } }])).toEqual(new Map());
	expect(stops([{ start: { time: 10n }, end: { absolute: 9n, frame: 2 } }])).toEqual(new Map());
	// One stopping where it starts holds nothing.
	expect(requestedRange({ start: { absolute: 9n, frame: 2 }, end: { absolute: 9n, frame: 2 } })).toEqual({
		start: 1n,
		end: 0n,
	});
	expect(requestedRange({ start: { absolute: 9n, frame: 1 }, end: { absolute: 9n, frame: 2 } })).toEqual({
		start: 9n,
		end: 9n,
	});
	// It covers no group either, so it neither stops nor starts one, nor keeps another range's
	// stop or start from applying.
	const empty = { start: { absolute: 9n, frame: 2 }, end: { absolute: 9n, frame: 2 } };
	expect(stops([empty])).toEqual(new Map());
	expect(positionFrames([empty])).toEqual(new Map());
	expect(stops([empty, position])).toEqual(new Map([[9n, 2]]));
	expect(positionFrames([empty, { start: { absolute: 9n, frame: 3 } }])).toEqual(new Map([[9n, 3]]));
});

test("a lite-07 frame bound applies by where each range is placed", () => {
	const at = (start: bigint, end?: bigint) => ({ start, end });
	const slice = { start: { absolute: 1n }, end: { absolute: 2n, frame: 1 } };
	const partway = { start: { absolute: 2n, frame: 1 } };
	const live = { start: liveAnchor(null) };
	const cut = new Map([[2n, 1]]);
	// One placed past the group leaves the bound, one placed at it or still waiting does not.
	for (const [placed, bounded] of [
		[at(3n), cut],
		[at(2n), new Map()],
		[undefined, new Map()],
	] as const) {
		expect(positionStops([slice, live], [at(1n, 3n), placed])).toEqual(bounded);
		expect(positionFrames([partway, live], [at(2n), placed])).toEqual(bounded);
	}
	// A live join ending partway through a group cuts it only from where it is placed.
	const ending = { ...live, end: { absolute: 2n, frame: 1 } };
	expect(positionStops([ending], [undefined])).toEqual(new Map());
	expect(positionStops([ending], [at(3n, 3n)])).toEqual(new Map());
	expect(positionStops([ending], [at(2n, 3n)])).toEqual(cut);
	// A time start still waiting lands at or before every group from its time on, so it cuts one there.
	const timed = { start: { time: 1n }, end: { absolute: 2n, frame: 1 } };
	expect(positionStops([timed], [undefined])).toEqual(cut);
	// One placed nowhere counts against no other either, and a time start placed below its time does.
	expect(positionStops([slice, ending], [at(1n, 3n), at(3n, 3n)])).toEqual(cut);
	expect(positionStops([slice, { start: { time: 3n } }], [at(1n, 3n), at(2n)])).toEqual(new Map());
});

test("lite-07 keeps empty ranges ending at Position(0, 0) on subscriptions and edits", async () => {
	const version = Version.DRAFT_07;
	const end = { absolute: 0n, frame: 0 };
	for (const range of [{ end }, { start: end, end }]) {
		const props = { priority: 0, ranges: [range] };
		const sub = new Subscribe({ ...props, id: 0n, broadcast: Path.from("room"), track: "video" });
		const read = async (msg: Subscribe | SubscribeUpdate) =>
			new Reader(undefined, await encodeMessage(version, msg), version);
		const initial = await Subscribe.decode(await read(sub), version);
		const edit = await SubscribeUpdate.decode(await read(new SubscribeUpdate(props)), version);
		for (const span of [initial, spanOf(version, edit.ranges ?? [])]) {
			expect(span.ranges).toEqual([range]);
			expect(requestedRanges(span)).toEqual([{ start: 1n, end: 0n }]);
		}
	}
});

test("lite-07 sends an absolute anchor as a Position at frame 0", async () => {
	const update = new SubscribeUpdate({
		priority: 0,
		ranges: [{ start: { absolute: 7n }, end: { absolute: 10n } }],
	});
	const got = await SubscribeUpdate.decode(
		new Reader(undefined, await encodeMessage(Version.DRAFT_07, update), Version.DRAFT_07),
		Version.DRAFT_07,
	);
	expect(got.ranges).toEqual([{ start: { absolute: 7n, frame: 0 }, end: { absolute: 10n, frame: 0 } }]);
	// Position(0, 0) as an exclusive end encodes without underflow.
	const zero = await SubscribeUpdate.decode(
		new Reader(
			undefined,
			await encodeMessage(
				Version.DRAFT_07,
				new SubscribeUpdate({ priority: 0, ranges: [{ end: { absolute: 0n } }] }),
			),
			Version.DRAFT_07,
		),
		Version.DRAFT_07,
	);
	expect(zero.ranges).toEqual([{ end: { absolute: 0n, frame: 0 } }]);
});

test("lite-07 carries every range, times and no start included, and older wires the span alone", async () => {
	// A model time is already a group start in the track's timescale: it goes out as is.
	const ranges = toWireRanges([{ start: 2n, end: 4n }, {}, { end: 3n }, { start: 1_500n, end: 3_000n }]);
	expect(ranges[3]).toEqual({ start: { time: 1_500n }, end: { time: 3_000n } });
	const message = new Subscribe({
		id: 1n,
		broadcast: Path.from("test"),
		track: "video",
		priority: 0,
		startGroup: 0n,
		ranges,
	});
	const decode = async (version: Version) =>
		Subscribe.decode(new Reader(undefined, await encodeMessage(version, message), version), version);
	expect((await decode(Version.DRAFT_07)).ranges).toEqual(ranges);
	const older = await decode(Version.DRAFT_05);
	expect([older.ranges, older.startGroup, older.endGroup]).toEqual([undefined, 0n, undefined]);
	await expect(encodeMessage(Version.DRAFT_07, new Subscribe({ ...message, ranges: [] }))).rejects.toThrow(
		"empty subscription range cannot be encoded",
	);
});

test("SubscribeStart round-trips on draft-05", async () => {
	const got = await responseRoundtrip(Version.DRAFT_05, {
		start: new SubscribeStart({ id: 0n, start: 42n, largest: "unknown" }),
	});
	if (!("start" in got)) throw new Error("expected start");
	expect([got.start.id, got.start.start, got.start.largest]).toEqual([0n, 42n, "unknown"]);
	// Before lite-07 one start answers the one range, and carries no largest.
	const position = { group: 3n, frame: 2 };
	for (const start of [
		new SubscribeStart({ id: 1n, start: 4n, largest: "unknown" }),
		new SubscribeStart({ id: 0n, largest: "unknown" }),
		new SubscribeStart({ id: 0n, start: 4n, largest: { position, ended: true } }),
	])
		await expect(encode(Version.DRAFT_06, { start })).rejects.toThrow();
	await expect(
		decodeSubscribeResponse(
			new Reader(undefined, new Uint8Array([4, 2, 0, 0]), Version.DRAFT_06),
			Version.DRAFT_06,
		),
	).rejects.toThrow(ProtocolViolation);
});

test("SubscribeStart answers one range with its start and the largest on draft-07", async () => {
	const position = { group: 3n, frame: 2 };
	// Type 4, length, Range ID, start plus one, Largest Type 2, group, frame, ended.
	const answered = new SubscribeStart({ id: 1n, start: 4n, largest: { position, ended: true } });
	expect(await encode(Version.DRAFT_07, { start: answered })).toEqual(new Uint8Array([4, 6, 1, 5, 2, 3, 2, 1]));
	// Unknown and Empty carry no fields; a start of 0 is a range with no group there.
	expect(await encode(Version.DRAFT_07, { start: new SubscribeStart({ id: 4n, largest: "unknown" }) })).toEqual(
		new Uint8Array([4, 3, 4, 0, 0]),
	);
	expect(
		await encode(Version.DRAFT_07, { start: new SubscribeStart({ id: 0n, start: 0n, largest: "empty" }) }),
	).toEqual(new Uint8Array([4, 3, 0, 1, 1]));
	for (const largest of ["unknown", "empty", { position, ended: false }, { position, ended: true }] as const) {
		for (const start of [undefined, 0n, 7n]) {
			const got = await responseRoundtrip(Version.DRAFT_07, {
				start: new SubscribeStart({ id: 2n, start, largest }),
			});
			if (!("start" in got)) throw new Error("expected start");
			expect([got.start.id, got.start.start, got.start.largest]).toEqual([2n, start, largest]);
		}
	}
	// Any other Largest Type or ended is malformed, and lite-07 leaves type 0 unused.
	for (const bytes of [
		[4, 6, 1, 5, 2, 3, 2, 2],
		[4, 3, 1, 5, 3],
		[0, 1, 4],
	]) {
		const malformed = new Reader(undefined, new Uint8Array(bytes), Version.DRAFT_07);
		await expect(decodeSubscribeResponse(malformed, Version.DRAFT_07)).rejects.toThrow(ProtocolViolation);
	}
});

test("SubscribeEnd round-trips on draft-05", async () => {
	// Type, length, exclusive final group.
	expect(await encode(Version.DRAFT_05, { end: new SubscribeEnd(7n) })).toEqual(new Uint8Array([1, 1, 7]));
	const got = await responseRoundtrip(Version.DRAFT_05, { end: new SubscribeEnd(7n) });
	expect("end" in got).toBe(true);
	if (!("end" in got)) throw new Error("expected end");
	expect(got.end.group).toBe(7n);
});

test("SubscribeEnd carries only its group on draft-07", async () => {
	expect(await encode(Version.DRAFT_07, { end: new SubscribeEnd(7n) })).toEqual(new Uint8Array([1, 1, 7]));
	const got = await responseRoundtrip(Version.DRAFT_07, { end: new SubscribeEnd(7n) });
	if (!("end" in got)) throw new Error("expected end");
	expect(got.end.group).toBe(7n);
});

// Lite-07 names a drop, a skip, and a stale verdict each under a type of its own, with no error
// code; the stale one carries its `Max Age` in plain milliseconds. Before lite-07 a drop carries an
// application code, read and dropped. Mirrors the Rust `lite07_drop_skip_and_old_have_types_of_their_own`.
test("lite-07 drop, skip, and old have types of their own", async () => {
	const v7 = Version.DRAFT_07;
	const drop: SubscribeResponse = { drop: new SubscribeDrop({ start: 3n, end: 5n }) };
	expect(await encode(v7, drop)).toEqual(new Uint8Array([2, 2, 3, 5]));
	const skip: SubscribeResponse = { skip: new SubscribeSkip({ start: 3n, end: 5n }) };
	expect(await encode(v7, skip)).toEqual(new Uint8Array([3, 2, 3, 5]));
	const old: SubscribeResponse = { old: new SubscribeOld({ start: 3n, end: 5n, maxAge: 7 }) };
	expect(await encode(v7, old)).toEqual(new Uint8Array([5, 3, 3, 5, 7]));
	// A partial millisecond rounds down, so no wider reader settles on it.
	const rounded: SubscribeResponse = { old: new SubscribeOld({ start: 3n, end: 5n, maxAge: 7.9 }) };
	expect(await encode(v7, rounded)).toEqual(new Uint8Array([5, 3, 3, 5, 7]));

	const gotSkip = await responseRoundtrip(v7, skip);
	if (!("skip" in gotSkip)) throw new Error("expected skip");
	expect([gotSkip.skip.start, gotSkip.skip.end]).toEqual([3n, 5n]);
	const gotOld = await responseRoundtrip(v7, { old: new SubscribeOld({ start: 3n, end: 5n, maxAge: 0 }) });
	if (!("old" in gotOld)) throw new Error("expected old");
	expect([gotOld.old.start, gotOld.old.end, gotOld.old.maxAge]).toEqual([3n, 5n, 0]);

	// Draft-06 carries an inclusive end and a code, and has neither skip nor old.
	expect(await encode(Version.DRAFT_06, drop)).toEqual(new Uint8Array([2, 3, 3, 4, 0]));
	const gotDrop = await decodeSubscribeResponse(
		new Reader(undefined, new Uint8Array([2, 3, 3, 4, 7]), Version.DRAFT_06),
		Version.DRAFT_06,
	);
	if (!("drop" in gotDrop)) throw new Error("expected drop");
	expect([gotDrop.drop.start, gotDrop.drop.end]).toEqual([3n, 5n]);
	for (const version of [Version.DRAFT_05, Version.DRAFT_06]) {
		await expect(encode(version, skip)).rejects.toThrow();
		await expect(encode(version, old)).rejects.toThrow();
		for (const body of [
			[3, 2, 3, 5],
			[5, 3, 3, 5, 7],
		])
			await expect(
				decodeSubscribeResponse(new Reader(undefined, new Uint8Array(body), version), version),
			).rejects.toThrow(ProtocolViolation);
	}
});

// The message giving a hole up: a skip, a finite stale verdict, or else a drop. Mirrors the Rust
// `SubscribeResponse::given_up`.
test("givenUp names a finite stale budget and drops the rest", () => {
	const v7 = Version.DRAFT_07;
	const kind = (resp: SubscribeResponse) => Object.keys(resp)[0];
	expect(kind(givenUp(1n, 2n, { reason: "skip" }, 5, v7))).toBe("skip");
	expect(kind(givenUp(1n, 2n, { reason: "drop" }, 5, v7))).toBe("drop");
	expect(givenUp(1n, 2n, { reason: "old", maxAge: 9 }, 5, v7)).toEqual({
		old: new SubscribeOld({ start: 1n, end: 2n, maxAge: 9 }),
	});
	// No budget of its own names the unjudged one, and none at all is a drop.
	expect(givenUp(1n, 2n, { reason: "old" }, 5, v7)).toEqual({
		old: new SubscribeOld({ start: 1n, end: 2n, maxAge: 5 }),
	});
	expect(kind(givenUp(1n, 2n, { reason: "old" }, undefined, v7))).toBe("drop");
	expect(kind(givenUp(1n, 2n, { reason: "old", maxAge: NO_MAX_DELAY }, 5, v7))).toBe("drop");
	// Judged under the publisher's max age alone, as no live join asked for one.
	expect(kind(givenUp(1n, 2n, { reason: "old", maxAge: 9 }, undefined, v7))).toBe("drop");
	// An unjudged budget at the no-limit bound is no budget either.
	expect(kind(givenUp(1n, 2n, { reason: "old" }, NO_MAX_DELAY, v7))).toBe("drop");
	// Before lite-07 every one is a drop.
	expect(kind(givenUp(1n, 2n, { reason: "skip" }, 5, Version.DRAFT_06))).toBe("drop");
	expect(kind(givenUp(1n, 2n, { reason: "old", maxAge: 9 }, 5, Version.DRAFT_06))).toBe("drop");
});

// Lite-07 carries a non-empty `[Group Start, Group End)`, which reaches but never passes the
// reserved group 2^64-1.
test("lite-07 drop spans are non-empty and stop at the reserved group", async () => {
	const top = (1n << 64n) - 1n;
	for (const [start, end] of [
		[0n, 1n],
		[3n, 4n],
		[0n, top],
		[top - 1n, top],
	]) {
		const drop = await responseRoundtrip(Version.DRAFT_07, { drop: new SubscribeDrop({ start, end }) });
		if (!("drop" in drop)) throw new Error("expected drop");
		expect([drop.drop.start, drop.drop.end]).toEqual([start, end]);
	}

	const decode = (body: number[]) =>
		decodeSubscribeResponse(new Reader(undefined, new Uint8Array(body), Version.DRAFT_07), Version.DRAFT_07);
	// A Group End not past its Group Start is a protocol violation, empty or reversed.
	await expect(decode([2, 2, 4, 4])).rejects.toThrow(ProtocolViolation);
	await expect(decode([2, 2, 4, 3])).rejects.toThrow(ProtocolViolation);

	// An empty or reversed span has no encoding.
	for (const [start, end] of [
		[3n, 3n],
		[3n, 1n],
	]) {
		await expect(encode(Version.DRAFT_07, { drop: new SubscribeDrop({ start, end }) })).rejects.toThrow(RangeError);
	}
	await expect(encode(Version.DRAFT_06, { drop: new SubscribeDrop({ start: 3n, end: 1n }) })).rejects.toThrow();
});

test("SubscribeDrop is type 0x2 on draft-05 and 0x1 on draft-04", async () => {
	const drop: SubscribeResponse = { drop: new SubscribeDrop({ start: 1n, end: 4n }) };

	const wire05 = await encode(Version.DRAFT_05, drop);
	expect(wire05[0]).toBe(2);

	const wire04 = await encode(Version.DRAFT_04, drop);
	expect(wire04[0]).toBe(1);

	const got = await responseRoundtrip(Version.DRAFT_05, drop);
	expect("drop" in got).toBe(true);
	if (!("drop" in got)) throw new Error("expected drop");
	expect([got.drop.start, got.drop.end]).toEqual([1n, 4n]);
});

test("SUBSCRIBE_OK is rejected on draft-05", async () => {
	await expect(encode(Version.DRAFT_05, { ok: new SubscribeOk({ priority: 1 }) })).rejects.toThrow();
});

test("frame bounds without their group bounds are rejected before encoding", async () => {
	const base = {
		id: 1n,
		broadcast: Path.from("room"),
		track: "video",
		priority: 0,
	};
	await expect(encodeSubscribe(new Subscribe({ ...base, startFrame: 3 }))).rejects.toThrow(
		"frame bound without a group bound",
	);
	await expect(encodeSubscribe(new Subscribe({ ...base, endFrame: 7 }))).rejects.toThrow(
		"frame bound without a group bound",
	);
});

test("model group ends convert to the wire without an off-by-one", () => {
	expect(inclusiveGroupEnd(undefined)).toBeUndefined();
	expect(inclusiveGroupEnd(1n)).toBe(0n);
	expect(inclusiveGroupEnd(10n)).toBe(9n);
	expect(() => inclusiveGroupEnd(0n)).toThrow("empty subscription range cannot be encoded");
});

// Lite-07 carries each range's `Priority` then `Group Order`, on a SUBSCRIBE's ranges and a
// SUBSCRIBE_UPDATE's retunes alike, and refuses an order it does not define. Mirrors the Rust
// `range_policy_roundtrips_on_lite07`.
test.each(["ascending", "descending"] as const)("lite-07 round-trips a range at a %s group order", async (order) => {
	const version = Version.DRAFT_07;
	const range = withPolicy({ start: { time: 5n } }, { priority: 3, order });
	const subscribe = new Subscribe({
		id: 1n,
		broadcast: Path.from("room"),
		track: "video",
		priority: 0,
		ranges: [range],
	});
	const got = await Subscribe.decode(
		new Reader(undefined, await encodeMessage(version, subscribe), version),
		version,
	);
	expect(got.ranges).toEqual([range]);
	// The subscription as a whole runs at its one range's policy.
	expect([got.priority, got.order]).toEqual([3, order]);

	const retune: [bigint, Retune][] = [[0n, { priority: 3, order, max: null }]];
	const update = await encodeMessage(version, new SubscribeUpdate({ priority: 0, ranges: [], retune }));
	// The length prefix, no range to retire or add, one retune: its Range ID, priority, order, then
	// no max age, then no wanted group.
	expect([...update]).toEqual([8, 0, 0, 1, 0, 3 + 128, order === "ascending" ? 1 : 0, 0, 0]);
	const decoded = await SubscribeUpdate.decode(new Reader(undefined, update, version), version);
	expect(decoded.retune).toEqual(retune);

	const invalid = new Uint8Array(update);
	invalid[6] = 2;
	await expect(SubscribeUpdate.decode(new Reader(undefined, invalid, version), version)).rejects.toThrow(
		ProtocolViolation,
	);
});

// Ranges at different policies: the subscription runs at the highest priority, newest first if any
// range there asks so.
test("a subscription runs at its most urgent range's policy", () => {
	expect(
		subscriptionPolicy([
			{ priority: 1, order: "ascending" },
			{ priority: 5, order: "ascending" },
		]),
	).toEqual({ priority: 5, order: "ascending" });
	expect(subscriptionPolicy([{ priority: 5, order: "ascending" }, { priority: 5 }])).toEqual({
		priority: 5,
		order: "descending",
	});
	expect(subscriptionPolicy([])).toEqual({ priority: 0, order: "descending" });
});

// A group goes out at the highest priority among the ranges still wanting it, at that priority's
// order with newest first breaking a tie, and falls to the next once it ages past the budget of
// every range at the top.
test("lite draft-07: a group goes out at the top range still wanting it", () => {
	const [short, long] = [1000, 2000];
	const ranges = new Map<bigint, { policy: Policy; budget: number }>([
		[0n, { policy: { priority: 5, order: "ascending" }, budget: long }],
		[1n, { policy: { priority: 5, order: "descending" }, budget: short }],
		[2n, { policy: { priority: 1, order: "ascending" }, budget: NO_MAX_DELAY }],
		[3n, { policy: { priority: 1, order: "ascending" }, budget: short }],
	]);
	const steer = { whole: { priority: 9, order: "ascending" as const }, steering: (id: bigint) => ranges.get(id) };

	const covers = [0n, 1n, 2n];
	// Newest first breaks a tie.
	expect(groupPolicy(steer, covers)).toEqual({ policy: { priority: 5, order: "descending" }, lasts: short });
	// The order of the range left at the top.
	expect(groupPolicy(steer, covers, short)).toEqual({ policy: { priority: 5, order: "ascending" }, lasts: long });
	// History keeps the group at its own priority.
	expect(groupPolicy(steer, covers, long)).toEqual({ policy: { priority: 1, order: "ascending" } });
	// A range ranked below that ages first lowers nothing.
	expect(groupPolicy(steer, [0n, 3n])).toEqual({ policy: { priority: 5, order: "ascending" } });
	// A retired range leaves the subscription's.
	expect(groupPolicy(steer, [7n])).toEqual({ policy: steer.whole });
	expect(groupPolicy(steer, [])).toEqual({ policy: steer.whole });
	// A retuned max age moves a group already aged past it.
	ranges.set(0n, { policy: { priority: 5, order: "ascending" }, budget: short });
	expect(groupPolicy(steer, [0n, 2n], short)).toEqual({ policy: { priority: 1, order: "ascending" } });
});

// No earlier wire has `Group Order`, so an ascending subscription falls back to descending,
// byte-identical to one that never asked.
test.each([Version.DRAFT_03, Version.DRAFT_05, Version.DRAFT_06])(
	"version %d falls back to a descending group order",
	async (version) => {
		const props = { id: 1n, broadcast: Path.from("room"), track: "video", priority: 3, maxDelay: 250 };
		const descending = await encodeMessage(version, new Subscribe(props));
		const ascending = await encodeMessage(version, new Subscribe({ ...props, order: "ascending" }));
		expect(ascending).toEqual(descending);
		const got = await Subscribe.decode(new Reader(undefined, ascending, version), version);
		expect(got.order).toBe("descending");

		const update = await encodeMessage(version, new SubscribeUpdate({ priority: 3, order: "ascending" }));
		expect(update).toEqual(await encodeMessage(version, new SubscribeUpdate({ priority: 3 })));
		const decoded = await SubscribeUpdate.decode(new Reader(undefined, update, version), version);
		expect(decoded.order).toBe("descending");
	},
);

// Lite-07 still carries a live join's deprecated `Min Age` beside its `Max Age`, on SUBSCRIBE and
// SUBSCRIBE_UPDATE alike: 0 ms beside a `Max Age` of 0 ms alone, and absent otherwise. An end refuses
// a live join, and an older wire carries it as no start. Mirrors the Rust
// `a_live_start_roundtrips_only_on_lite07`.
test("a live start round-trips only on lite-07", async () => {
	const version = Version.DRAFT_07;
	for (const [max, wire] of [
		[null, [3, 0, 0]],
		[0, [3, 1, 1]],
		[60, [3, 0, 61]],
	] as const) {
		const ranges: WireRange[] = [{ start: liveAnchor(max), end: { time: 9n } }];
		const props = { id: 1n, broadcast: Path.from("room"), track: "video", priority: 3, ranges };
		const subscribe = await encodeMessage(version, new Subscribe(props));
		expect((await Subscribe.decode(new Reader(undefined, subscribe, version), version)).ranges).toEqual(ranges);
		const update = await encodeMessage(version, new SubscribeUpdate({ priority: 3, ranges }));
		expect((await SubscribeUpdate.decode(new Reader(undefined, update, version), version)).ranges).toEqual(ranges);
		// The type, min age, and max age, then the end's type and time, an empty retune list, and `Meta`.
		expect(`${update}`).toContain(`,${wire},1,9,`);
	}
	// The model's own min age says nothing of what goes out.
	for (const min of [null, Duration.ZERO, Duration.micros(1500)]) {
		expect(toWireRanges(rangesOf([{ start: { live: { min, max: Duration.millis(5) } } }]))).toEqual([
			{ start: { live: { latest: false, max: 5 } } },
		]);
	}
	expect(requestedRanges({ startFrame: 0, ranges: [{ start: liveAnchor(null) }] })).toEqual([
		{ start: { live: { min: null, max: null } } },
	]);

	// No start on a wire without the Anchor, which carries only the span.
	const legacy = Version.DRAFT_06;
	const span = wireSpan([{ start: { live: { min: null, max: Duration.ZERO } } }]);
	expect(span).toEqual({ start: undefined, end: undefined });
	const props = { id: 1n, broadcast: Path.from("room"), track: "video", priority: 3, startGroup: span.start };
	const old = await Subscribe.decode(
		new Reader(undefined, await encodeMessage(legacy, new Subscribe(props)), legacy),
		legacy,
	);
	expect(old.startGroup).toBeUndefined();

	// A live end is refused both ways.
	await expect(
		encodeMessage(version, new SubscribeUpdate({ priority: 3, ranges: [{ end: liveAnchor(null) as never }] })),
	).rejects.toThrow();
	// A range ending at time 250 differs from one starting live first in its Anchor Types: turn its
	// end's Time (1) into Live (3).
	const timed = await encodeMessage(version, new SubscribeUpdate({ priority: 3, ranges: [{ end: { time: 250n } }] }));
	const live = await encodeMessage(
		version,
		new SubscribeUpdate({ priority: 3, ranges: [{ start: liveAnchor(null) }] }),
	);
	const at = timed.findIndex((byte, index) => byte === 0 && live[index] === 3);
	expect(timed[at + 1]).toBe(1);
	const ended = Uint8Array.from(timed);
	ended[at + 1] = 3;
	await expect(SubscribeUpdate.decode(new Reader(undefined, ended, version), version)).rejects.toThrow(
		ProtocolViolation,
	);
});

const maxAges: (number | null)[] = await Bun.file(
	new URL("../../../../rs/moq-net/fixtures/live-max-age.json", import.meta.url),
).json();

test("lite-07 preserves finite max ages through forwarding and retuning", async () => {
	const version = Version.DRAFT_07;
	const placed = new Map([[1, 5n]]);
	const sent = new LiveRanges(version, []);
	const received = new LiveRanges(version, []);
	for (const max of maxAges) {
		const join = { start: { live: { min: null, max: max === null ? null : Duration.millis(max) } } };
		const model = rangesOf([join, join]);
		const ranges = toWireRanges(model, placed);
		expect(ranges).toEqual([{ start: liveAnchor(max) }, { start: { joined: { absolute: 5n, frame: 0, max } } }]);
		const msg = new Subscribe({ id: 1n, broadcast: Path.from("room"), track: "video", priority: 0, ranges });
		const got = await Subscribe.decode(new Reader(undefined, await encodeMessage(version, msg), version), version);
		expect(requestedRanges(got).map(rangeBudget)).toEqual(model.map(rangeBudget));
		expect(requestedPlaced(got)).toEqual(placed);

		const edit = sent.edit(ranges);
		const update = new SubscribeUpdate({ priority: 0, remove: edit.remove, ranges: edit.add, retune: edit.retune });
		const reader = new Reader(undefined, await encodeMessage(version, update), version);
		received.apply(await SubscribeUpdate.decode(reader, version));
		expect(received.entries()).toEqual(sent.entries());
		expect(received.ranges().map(({ start }) => (start?.live ?? start?.joined)?.max)).toEqual([max, max]);
	}
});

test("only unlimited drops a stale verdict and only zero or unlimited use default grace", () => {
	for (const max of maxAges) {
		const budget = rangeBudget({
			start: { live: { min: Duration.ZERO, max: max === null ? null : Duration.millis(max) } },
		});
		expect(grace(Duration.millis(budget))).toEqual(max ? Duration.millis(max) : GRACE);
		const verdict = givenUp(1n, 2n, { reason: "old", maxAge: budget }, 5, Version.DRAFT_07);
		if (max === null) expect(verdict).toHaveProperty("drop");
		else expect(verdict).toEqual({ old: new SubscribeOld({ start: 1n, end: 2n, maxAge: max }) });
	}
});

// Subscriber Max Age is bare milliseconds before lite-07, so no limit goes out as the largest
// value every peer reads and reads back as no limit. Lite-01/02 carry none, and lite-07 none
// either, since each live start carries its own. Mirrors the Rust
// `max_delay_is_carried_only_before_lite07`.
test("max delay is carried only before lite-07", async () => {
	// After the size, the priority, and the order: lite-07 goes straight on to its ranges.
	const field = async (version: Version, maxDelay: number | null) =>
		(await encodeMessage(version, new SubscribeUpdate({ priority: 0, maxDelay, ranges: [] }))).slice(3);
	expect(await field(Version.DRAFT_07, 250)).toEqual(await field(Version.DRAFT_07, null));

	for (const version of [
		Version.DRAFT_01,
		Version.DRAFT_02,
		Version.DRAFT_03,
		Version.DRAFT_04,
		Version.DRAFT_05,
		Version.DRAFT_06,
		Version.DRAFT_07,
	]) {
		for (const maxDelay of [...maxAges, 250]) {
			const legacy = maxDelay === Number.MAX_SAFE_INTEGER ? null : maxDelay;
			const expected = {
				[Version.DRAFT_01]: null,
				[Version.DRAFT_02]: null,
				[Version.DRAFT_03]: legacy,
				[Version.DRAFT_04]: legacy,
				[Version.DRAFT_05]: legacy,
				[Version.DRAFT_06]: legacy,
				[Version.DRAFT_07]: null,
			}[version];
			const props = { id: 1n, broadcast: Path.from("room"), track: "video", priority: 3, maxDelay };
			const subscribe = await encodeMessage(version, new Subscribe(props));
			expect((await Subscribe.decode(new Reader(undefined, subscribe, version), version)).maxDelay).toBe(
				expected,
			);
			const message = new SubscribeUpdate({ priority: 3, maxDelay, ranges: [] });
			if (version === Version.DRAFT_01 || version === Version.DRAFT_02) {
				await expect(encodeMessage(version, message)).rejects.toThrow();
				continue;
			}
			const update = await encodeMessage(version, message);
			expect((await SubscribeUpdate.decode(new Reader(undefined, update, version), version)).maxDelay).toBe(
				expected,
			);
		}
	}
});

// Rust reads any bare-milliseconds max delay at or past the sentinel as no limit, so one too wide
// for a JS number does too rather than failing the decode.
test("a max delay past the largest safe value before lite-07 is no limit", async () => {
	for (const version of [Version.DRAFT_03, Version.DRAFT_06]) {
		// A max delay of 0 is a one-byte varint, found where an update with 1 differs.
		const encode = (maxDelay: number) =>
			encodeMessage(version, new SubscribeUpdate({ priority: 0, maxDelay, ranges: [] }));
		const update = await encode(0);
		const other = await encode(1);
		const at = update.findIndex((byte, index) => byte !== other[index]);
		for (const millis of [2n ** 53n, 2n ** 62n - 1n]) {
			const wide = new Uint8Array(8);
			new DataView(wide.buffer).setBigUint64(0, millis | (0b11n << 62n));
			const bytes = Uint8Array.from([
				update[0] + 7,
				...update.subarray(1, at),
				...wide,
				...update.subarray(at + 1),
			]);
			expect((await SubscribeUpdate.decode(new Reader(undefined, bytes, version), version)).maxDelay).toBeNull();
		}
	}
});

test("optional subscriber milliseconds reject unsafe budgets", async () => {
	for (const maxDelay of [-1, 0.5, Number.MAX_SAFE_INTEGER + 1]) {
		await expect(
			encodeMessage(
				Version.DRAFT_06,
				new Subscribe({ id: 1n, broadcast: Path.from("room"), track: "video", priority: 3, maxDelay }),
			),
		).rejects.toThrow(RangeError);
		await expect(encodeMessage(Version.DRAFT_06, new SubscribeUpdate({ priority: 3, maxDelay }))).rejects.toThrow(
			RangeError,
		);
	}
});

test("wanted group survives lite-07 and disappears on legacy wires", async () => {
	for (const version of [Version.DRAFT_05, Version.DRAFT_06, Version.DRAFT_07]) {
		for (const wantedGroup of [undefined, 0n, 3n, BigInt(Number.MAX_SAFE_INTEGER)]) {
			const update = new SubscribeUpdate({ priority: 7, wantedGroup, ranges: [] });
			const encoded = await encodeMessage(version, update);
			const decoded = await SubscribeUpdate.decode(new Reader(undefined, encoded, version), version);
			expect(decoded.wantedGroup).toBe(version === Version.DRAFT_07 ? wantedGroup : undefined);
		}
	}
});

test("wanted groups refuse malformed input before writing bytes", async () => {
	for (const wantedGroup of [-1n]) {
		expect(() => new SubscribeUpdate({ priority: 0, wantedGroup })).toThrow(RangeError);
		const update = new SubscribeUpdate({ priority: 0 });
		update.wantedGroup = wantedGroup;
		await expect(encodeMessage(Version.DRAFT_07, update)).rejects.toThrow(RangeError);
	}
});

// Before lite-07 a range is an inclusive Group Start and Group End, refused reversed. Mirrors the
// Rust `drop_ranges_before_lite07_are_inclusive`.
for (const version of [Version.DRAFT_05, Version.DRAFT_06]) {
	test(`SUBSCRIBE_DROP ranges are inclusive on ${version}`, async () => {
		// Group Start 3, Group End 1.
		const malformed = new Reader(undefined, new Uint8Array([3, 3, 1, 0]), version);
		await expect(SubscribeDrop.decode(malformed, version)).rejects.toThrow("invalid group range");
		const max = (1n << 62n) - 1n;
		for (const [start, end] of [
			[2n, 2n],
			[1n, 4n],
			[max, max + 1n],
		]) {
			const got = await responseRoundtrip(version, { drop: new SubscribeDrop({ start, end }) });
			if (!("drop" in got)) throw new Error("missing drop");
			expect([got.drop.start, got.drop.end]).toEqual([start, end]);
		}
	});
}

// An update sends only the ranges that changed, and the publisher resolves the same list, with the
// same Range IDs, as the subscriber holds. Mirrors the Rust `lite07_updates_edit_only_the_changed_ranges`.
test("lite-07 updates edit only the changed ranges", async () => {
	const version = Version.DRAFT_07;
	const a = { start: { time: 1n }, end: { time: 4n } };
	const b = {};
	const c = { start: { time: 9_000n } };
	const sent = new LiveRanges(version, [a, b]);
	const live = new LiveRanges(version, [a, b]);
	const step = async (ranges: WireRange[], remove: bigint[], add: WireRange[]) => {
		const edit = sent.edit(ranges);
		expect(edit).toEqual({ remove, add, retune: [], fillIds: [], probeIds: [] });
		const update = new SubscribeUpdate({ priority: 0, remove: edit.remove, ranges: edit.add });
		const got = await SubscribeUpdate.decode(
			new Reader(undefined, await encodeMessage(version, update), version),
			version,
		);
		live.apply(got);
		expect(live.entries()).toEqual(sent.entries());
	};
	await step([b, a], [], []);
	await step([a, c], [1n], [c]);
	await step([c, c, a], [], [c]);
	await step([b], [0n, 2n, 3n], [b]);
	expect(live.entries()).toEqual([[4n, b]]);

	// An id never assigned or already retired, or nothing left live, is refused.
	const refused = (remove: bigint[], ranges: WireRange[]) =>
		new LiveRanges(version, [a]).apply(new SubscribeUpdate({ priority: 0, remove, ranges }));
	expect(() => refused([1n], [a])).toThrow(ProtocolViolation);
	expect(() => refused([0n, 0n], [a])).toThrow(ProtocolViolation);
	expect(() => refused([0n], [])).toThrow(ProtocolViolation);
});

// An update retunes a live join wanted under another max alone in place, keeping its Range ID and
// so where it was placed; anything else about it changing replaces it, as does widening one that
// joined at the latest group alone. The publisher refuses a retune naming no live join, or one
// twice. Mirrors the Rust `lite07_retunes_a_live_join_in_place`.
test("lite-07 retunes a live join in place", async () => {
	const version = Version.DRAFT_07;
	const live = (max: number | null): WireRange => ({ start: liveAnchor(max) });
	const time: WireRange = { start: { time: 5n } };
	const sent = new LiveRanges(version, [live(500), time]);
	const side = new LiveRanges(version, [live(500), time]);

	const edit = sent.edit([live(2000), time]);
	expect(edit).toEqual({ remove: [], add: [], retune: [[0n, max(2000)]], fillIds: [], probeIds: [] });
	const update = new SubscribeUpdate({ priority: 0, remove: edit.remove, ranges: edit.add, retune: edit.retune });
	const got = await SubscribeUpdate.decode(
		new Reader(undefined, await encodeMessage(version, update), version),
		version,
	);
	expect(side.apply(got)).toEqual({ retired: [], added: [], retuned: [[0n, live(2000)]] });
	expect(side.entries()).toEqual(sent.entries());

	// Another end is another join, placed afresh.
	const ended: WireRange = { ...live(2000), end: { time: 9n } };
	const moved = sent.edit([ended, time]);
	expect(moved).toEqual({ remove: [0n], add: [ended], retune: [], fillIds: [], probeIds: [] });
	side.apply(new SubscribeUpdate({ priority: 0, remove: moved.remove, ranges: moved.add }));

	const retune = (ranges: LiveRanges, retune: [bigint, Retune][]) =>
		ranges.apply(new SubscribeUpdate({ priority: 0, remove: [], ranges: [], retune }));
	// Fresh copies of what `side` holds, since a refused edit ends the session: 0 retired, 1 a time
	// start, 2 a live join.
	const held = () => {
		const ranges = new LiveRanges(version, [live(500), time, ended]);
		ranges.apply(new SubscribeUpdate({ priority: 0, remove: [0n], ranges: [] }));
		return ranges;
	};
	expect(held().entries()).toEqual(side.entries());
	// A time start has no max age, but takes a new policy.
	expect(() => retune(held(), [[1n, max(5)]])).toThrow(ProtocolViolation);
	expect(retune(held(), [[1n, { priority: 2, order: "ascending", max: null }]]).retuned).toEqual([
		[1n, { ...time, priority: 2, order: "ascending" }],
	]);
	expect(() => retune(held(), [[0n, max(null)]])).toThrow(ProtocolViolation);
	expect(() =>
		retune(held(), [
			[2n, max(null)],
			[2n, max(null)],
		]),
	).toThrow(ProtocolViolation);
	expect(retune(side, [[2n, max(null)]]).retuned).toEqual([[2n, { ...live(null), end: { time: 9n } }]]);
});

// A live join that asked for the latest group alone is replaced once it widens, since a deployed 0.22
// publisher keeps it at the group it joined at, with no `Min Age` this time. One narrowed to that
// group alone is retuned, and widens in place again, as its start never moved. Mirrors the Rust
// `lite07_replaces_a_latest_join_that_widens`.
test("lite-07 replaces a latest join that widens", () => {
	const live = (max: number): WireRange => ({ start: liveAnchor(max) });
	const none = { remove: [], add: [], retune: [], fillIds: [], probeIds: [] };
	const sent = new LiveRanges(Version.DRAFT_07, [live(0)]);
	expect(sent.edit([live(5000)])).toEqual({ ...none, remove: [0n], add: [live(5000)] });
	for (const to of [0, 5000]) {
		expect(sent.edit([live(to)])).toEqual({ ...none, retune: [[1n, max(to)]] });
		// Asked already.
		expect(sent.edit([live(to)])).toEqual(none);
	}
});

// A placed join retunes its max age in place like a live one, kept where it was placed; one placed
// elsewhere is another range. Mirrors the Rust `lite07_retunes_a_placed_join_in_place`.
test("lite-07 retunes a placed join in place", () => {
	const version = Version.DRAFT_07;
	const joined = (absolute: bigint, max: number | null): WireRange => ({
		start: { joined: { absolute, frame: 2, max } },
	});
	const sent = new LiveRanges(version, [joined(5n, 500)]);
	const side = new LiveRanges(version, [joined(5n, 500)]);
	const edit = sent.edit([joined(5n, null)]);
	expect(edit).toEqual({ remove: [], add: [], retune: [[0n, max(null)]], fillIds: [], probeIds: [] });
	side.apply(new SubscribeUpdate({ priority: 0, remove: edit.remove, ranges: edit.add, retune: edit.retune }));
	expect(side.entries()).toEqual([[0n, joined(5n, null)]]);

	expect(sent.edit([joined(6n, null)])).toEqual({
		remove: [0n],
		add: [joined(6n, null)],
		retune: [],
		fillIds: [],
		probeIds: [],
	});
});

// A live start's max rides in milliseconds plus one, rounded up, 0 for no limit.
// Mirrors the Rust `a_live_starts_max_age_roundtrips_on_lite07`.
test("a live start's max round-trips on lite-07", async () => {
	const version = Version.DRAFT_07;
	for (const [max, wire] of [
		[null, null],
		[Duration.ZERO, 0],
		[Duration.millis(250), 250],
		[Duration.micros(1500), 2],
	] as const) {
		const ranges = toWireRanges(rangesOf([{ start: { live: { min: null, max } } }]));
		expect(ranges).toEqual([{ start: liveAnchor(wire) }]);
		const props = { id: 1n, broadcast: Path.from("room"), track: "video", priority: 3, ranges };
		const subscribe = await encodeMessage(version, new Subscribe(props));
		const got = await Subscribe.decode(new Reader(undefined, subscribe, version), version);
		expect(got.ranges).toEqual(ranges);
		expect(requestedRanges(got)).toEqual([
			{
				start: {
					live: { min: wire === 0 ? Duration.ZERO : null, max: wire === null ? null : Duration.millis(wire) },
				},
			},
		]);
	}
});

// An edit resolves to the Range IDs it names. Mirrors the Rust `lite07_an_edit_names_its_range_ids`.
test("lite-07 an edit names its range ids", () => {
	const live = new LiveRanges(Version.DRAFT_07, [{}]);
	const range = (group: bigint): WireRange => ({ start: { absolute: group } });
	const edit = (remove: bigint[], ranges: WireRange[]) =>
		live.apply(new SubscribeUpdate({ priority: 0, remove, ranges }));
	expect(edit([], [])).toEqual({ retired: [], added: [], retuned: [] });
	expect(edit([0n], [range(4n), range(5n)])).toEqual({
		retired: [0n],
		added: [
			[1n, range(4n)],
			[2n, range(5n)],
		],
		retuned: [],
	});
	expect(edit([1n], [range(6n)])).toEqual({ retired: [1n], added: [[3n, range(6n)]], retuned: [] });
	expect(live.entries()).toEqual([
		[2n, range(5n)],
		[3n, range(6n)],
	]);
});

// An edit to ranges too large for a SUBSCRIBE is refused before anything changes, so the live
// ranges stay those last sent and the next edit is made against them. Mirrors the Rust
// `lite07_a_refused_edit_leaves_the_ranges_as_sent`.
test("lite-07 a refused edit leaves the ranges as sent", () => {
	const live = new LiveRanges(Version.DRAFT_07, [{}]);
	const wide: WireRange[] = Array.from({ length: Math.floor(MAX_MESSAGE_SIZE / 4) }, (_, group) => ({
		start: { absolute: BigInt(group) << 20n },
		end: { absolute: (BigInt(group) << 20n) + 1n },
	}));
	expect(() => live.edit(wide)).toThrow("too many ranges");
	expect(live.entries()).toEqual([[0n, {}]]);
	expect(live.next()).toBe(1n);
	expect(live.edit(wide.slice(0, 2))).toEqual({
		remove: [0n],
		add: wide.slice(0, 2),
		retune: [],
		fillIds: [],
		probeIds: [],
	});
});
