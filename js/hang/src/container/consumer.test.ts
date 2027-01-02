import { afterEach, beforeEach, expect, spyOn, test } from "bun:test";
import { readFileSync } from "node:fs";
import { Duration, type Installed, now } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { type Group, Errors as NetError, SessionCode, StreamCode, Time, Track, Varint } from "@moq/net";
import { DropSet } from "../../../net/src/drops.ts";
import { hooks } from "../../../net/src/internal.ts";
import { Skips } from "../../../net/src/skips.ts";
import { AudioConfigSchema } from "../catalog/audio.ts";
import { decodeInitSegment, type InitSegment } from "../cmaf/decode.ts";
import { Format as CmafFormat } from "../cmaf/format.ts";
import { playback } from "./consumer.test-util.ts";
import { Consumer, type Read } from "./consumer.ts";
import { Format as CtsFormat } from "./cts.ts";
import type { Format as ContainerFormat } from "./format.ts";
import { Format as LegacyFormat, Producer as LegacyProducer } from "./legacy.ts";
import * as Loc from "./loc.ts";
import type { Frame } from "./types.ts";

const FIXTURES = JSON.parse(readFileSync(new URL("../cmaf/fixtures.json", import.meta.url), "utf8"));
function fragment(name: string): Uint8Array {
	return new Uint8Array(Buffer.from(FIXTURES[name], "base64"));
}
const TIMESCALE = 90_000;
const TEST_INIT: InitSegment = {
	timescale: TIMESCALE,
	trackId: 1,
	kind: "video",
	defaultSampleDuration: 0,
	defaultSampleSize: 0,
	defaultSampleFlags: 0,
};

function encodeLegacyFrame(timestamp: number, payload: Uint8Array): Uint8Array {
	const tsBytes = Varint.encode(timestamp);
	const data = new Uint8Array(tsBytes.byteLength + payload.byteLength);
	data.set(tsBytes, 0);
	data.set(payload, tsBytes.byteLength);
	return data;
}

/** A LOC frame carrying only the timestamp property (0x10). */
function encodeLocFrame(timestamp: number, payload: Uint8Array): Uint8Array {
	return Loc.encode({ timestamp, payload });
}

/** Write each group of `[timestamp, payload]` LOC frames to `track`, then close it. */
function writeLoc(track: Track.Producer, groups: [number, number[]][][]) {
	for (const frames of groups) {
		const group = hooks.appendEmpty(track, Time.Timestamp.fromMicros(frames[0][0]));
		for (const [timestamp, payload] of frames) {
			group.writeFrame({
				payload: encodeLocFrame(timestamp, new Uint8Array(payload)),
				timestamp: Time.Timestamp.fromMicros(timestamp),
			});
		}
		group.finish();
	}
	track.finish();
	track.close();
}

/** A moq-net timestamp of `ticks` at the test track's timescale. */
function at(ticks: number): Time.Timestamp {
	return new Time.Timestamp(ticks, Time.Timescale(TIMESCALE));
}

// Fixed cadence keeps timing-only tests independent of CMAF parsing.
const timedLegacy: ContainerFormat = {
	decode(payload) {
		return new LegacyFormat("video")
			.decode(payload)
			.map((frame) => ({ ...frame, duration: Duration.micros(33_333) }));
	},
};
/** A one-byte legacy frame at the test track timestamp. */
function timedFrame(data: number, timestamp: number, _sequence: number): Group.Frame {
	const payload = encodeLegacyFrame(Math.round((timestamp / TIMESCALE) * 1_000_000), new Uint8Array([data]));
	return { payload, timestamp: at(timestamp) };
}

// Every test runs on its own Manual clock, so the consumer's waits move only when a test advances it.
let clock: Manual;
let installed: Installed;
beforeEach(() => {
	clock = new Manual();
	installed = clock.install();
});
afterEach(() => {
	installed.close();
});

/** Let the consumer's group readers drain what's been written, without moving time. */
function flush(): Promise<void> {
	return clock.advance(Duration.ZERO);
}

/** Flush, then return what `read` settled with, or "pending" if it is still waiting. */
async function poll<T>(read: Promise<T>): Promise<T | "pending"> {
	const flushed = flush();
	try {
		return await Promise.race([read, flushed.then(() => "pending" as const)]);
	} finally {
		await flushed;
	}
}

// Keep transport drift filtering out of container-consumer tests. These cases
// exercise the consumer's own max delay policy against a complete retained track.
// These tests write every group up front and only then read, so they ask for history
// rather than the live edge.
function replay(track: Track.Producer): Track.Subscriber {
	return track.subscribe({ ranges: [{ order: "ascending" }] });
}
// A subscription from group `from` on whose missing groups an unserved fill owes, as a session's
// feed would, so its ordered read waits `max` for each hole before giving it up.
function owed(track: Track.Producer, max: number, from: bigint): Track.Subscriber {
	track.requests();
	// Unaccepted, the track has no media time, so a hole expires by when the groups past it landed.
	const subscriber = track.subscribe({
		ranges: [{ start: { live: { min: null, max: Duration.millis(max) } } }],
	});
	subscriber.withRange({ start: { included: from } });
	return subscriber;
}
// A track at hang's microsecond timescale, as `trackInfo` pins it: the Legacy producer opens each
// keyframe's group at its timestamp. No publisher max age, so a reader reaches superseded groups.
function micro(name: string): Track.Producer {
	return new Track.Producer(name, { timescale: Time.Timescale.MICRO, maxAge: null });
}

// --- LegacyFormat ---

test("LegacyFormat decodes a valid frame", () => {
	const format = new LegacyFormat("data");
	const payload = new Uint8Array([0xde, 0xad]);
	const timestamp = 1000;
	const frame = encodeLegacyFrame(timestamp, payload);

	const result = format.decode(frame);

	expect(result).toHaveLength(1);
	expect(result[0].timestamp.asMicros()).toBe(timestamp);
	expect(result[0].payload).toEqual(payload);
	expect(result[0].keyframe).toBe(false);
});

test("LegacyFormat preserves a duration marker", () => {
	const format = new LegacyFormat("video");
	const frame = encodeLegacyFrame(1000, new Uint8Array());

	const [marker] = format.decode(frame);
	expect(marker.timestamp.asMicros()).toBe(1000);
	expect(marker.payload).toHaveLength(0);
	expect(format.end(marker)).toEqual(Duration.micros(1000));
});

test("LegacyFormat always returns keyframe: false", () => {
	const format = new LegacyFormat("data");
	const frame = encodeLegacyFrame(0, new Uint8Array([0x01]));

	const [decoded] = format.decode(frame);
	expect(decoded.keyframe).toBe(false);
});

test("LegacyFormat always returns exactly one frame", () => {
	const format = new LegacyFormat("data");
	const frame = encodeLegacyFrame(5000, new Uint8Array([0x01, 0x02, 0x03]));

	const result = format.decode(frame);
	expect(result).toHaveLength(1);
});

test("LegacyFormat decodes no frame from a data track's empty object and throws on a media track's", () => {
	expect(new LegacyFormat("data").decode(new Uint8Array(0))).toEqual([]);
	expect(() => new LegacyFormat("video").decode(new Uint8Array(0))).toThrow();
});

test("Legacy Producer refuses a group below the previous group start", () => {
	const track = micro("test");
	const producer = new LegacyProducer(track, new LegacyFormat("video"));
	producer.encode(new Uint8Array([1]), Duration.micros(20_000), true);
	producer.encode(new Uint8Array([1]), Duration.micros(33_000), false);
	expect(() => producer.encode(new Uint8Array([1]), Duration.micros(16_000), true)).toThrow(
		"below the previous group start",
	);
	producer.finish();
});

test("Legacy Producer accepts B-frames within a group", () => {
	const track = micro("test");
	const producer = new LegacyProducer(track, new LegacyFormat("video"));
	producer.encode(new Uint8Array([1]), Duration.micros(0), true);
	producer.encode(new Uint8Array([1]), Duration.micros(66_000), false);
	producer.encode(new Uint8Array([1]), Duration.micros(33_000), false);
	producer.finish();
});

test("Legacy Producer accepts open-GOP leading pictures above the previous group", () => {
	const track = micro("test");
	const producer = new LegacyProducer(track, new LegacyFormat("video"));
	producer.encode(new Uint8Array([1]), Duration.micros(0), true);
	producer.encode(new Uint8Array([1]), Duration.micros(33_000), false);
	producer.encode(new Uint8Array([1]), Duration.micros(66_000), true);
	producer.encode(new Uint8Array([1]), Duration.micros(50_000), false);
	producer.finish();
});

test("Legacy Producer continues a group at a keyframe overlapping it, and drops a leading picture before it with those after it", async () => {
	const track = micro("test");
	const subscriber = track.subscribe({ ranges: [{ order: "ascending" }] });
	const producer = new LegacyProducer(track, new LegacyFormat("video"));
	for (const [timestamp, keyframe] of [
		[100_000, true],
		[166_000, false],
		[133_000, false],
		// A splice dipping below the newest frame continues the group.
		[150_000, true],
		[183_000, false],
		// Past the newest frame: a new group, whose leading picture at 183_000 presents with the last,
		// and whose later leading picture at 190_000 may reference it. 233_000 never does.
		[200_000, true],
		[183_000, false],
		[190_000, false],
		[233_000, false],
	] as const) {
		producer.encode(new Uint8Array([1]), Duration.micros(timestamp), keyframe);
	}
	producer.finish();
	const groups = (await readGroups(subscriber, 200_000n)).map(([, frames]) =>
		frames.filter(([, size]) => size > 0).map(([timestamp]) => timestamp),
	);
	expect(groups).toEqual([
		[100_000, 166_000, 133_000, 150_000, 183_000],
		[200_000, 233_000],
	]);
});

test("Legacy Producer drops a keyframe overlapping a closed group", () => {
	const track = micro("test");
	const producer = new LegacyProducer(track, new LegacyFormat("video"));
	producer.encode(new Uint8Array([1]), Duration.micros(100_000), true);
	producer.encode(new Uint8Array([1]), Duration.micros(166_000), false);
	producer.discontinuity(Duration.micros(200_000));
	const largest = track.largest()?.group;
	producer.encode(new Uint8Array([1]), Duration.micros(150_000), true);
	producer.encode(new Uint8Array([1]), Duration.micros(183_000), false);
	expect(track.largest()?.group).toBe(largest);
	producer.finish();
});

test("Legacy Producer ends the group at the next keyframe without a marker", async () => {
	const track = micro("test");
	const subscriber = track.subscribe({ ranges: [{ order: "ascending" }] });
	const producer = new LegacyProducer(track, new LegacyFormat("video"));
	producer.encode(new Uint8Array([0xde, 0xad]), Duration.micros(0), true);
	producer.encode(new Uint8Array([0xbe, 0xef]), Duration.micros(10_000), false);
	producer.encode(new Uint8Array([0xca, 0xfe]), Duration.micros(20_000), true);
	producer.finish();

	const group = await subscriber.recvGroup();
	expect(group).toBeDefined();
	const frames: { timestamp: number; size: number }[] = [];
	for (;;) {
		const frame = await group?.readFrame();
		if (!frame) break;
		const [timestamp, payload] = Varint.decode(frame.payload);
		frames.push({ timestamp: timestamp, size: payload.byteLength });
	}
	expect(frames).toEqual([
		{ timestamp: 0, size: 2 },
		{ timestamp: 10_000, size: 2 },
	]);
	expect(group?.end).toBe(20_000n);
});

test("Legacy Producer omits a reordered group's presentation endpoint marker", async () => {
	const track = micro("test");
	const subscriber = track.subscribe({ ranges: [{ order: "ascending" }] });
	const producer = new LegacyProducer(track, new LegacyFormat("video"));
	for (const [index, timestamp] of [0, 120_000, 40_000, 80_000].entries()) {
		producer.encode(new Uint8Array([1]), Duration.micros(timestamp), index === 0);
	}
	producer.encode(new Uint8Array([1]), Duration.micros(160_000), true);
	producer.discontinuity(Duration.micros(200_000));
	producer.finish();
	const group = await subscriber.recvGroup();
	expect(group).toBeDefined();
	let count = 0;
	while (await group?.readFrame()) count++;
	expect(count).toBe(4);
	expect(group?.end).toBe(160_000n);
	const next = await subscriber.recvGroup();
	expect(next).toBeDefined();
	await next?.readFrame();
	expect(await next?.readFrame()).toBeUndefined();
	expect(next?.end).toBe(200_000n);
});

test("Legacy Producer estimates the tail from the current cadence", async () => {
	const track = micro("test");
	const subscriber = track.subscribe({ ranges: [{ order: "ascending" }] });
	const producer = new LegacyProducer(track, new LegacyFormat("video"));
	for (const [index, timestamp] of [0, 16_000, 32_000, 65_000, 98_000].entries()) {
		producer.encode(new Uint8Array([1]), Duration.micros(timestamp), index === 0);
	}
	producer.finish();
	const group = await subscriber.recvGroup();
	expect(group).toBeDefined();
	while (await group?.readFrame()) {}
	expect(group?.end).toBe(131_000n);
});

test("Legacy Producer rejects a backwards discontinuity without closing the group", async () => {
	const track = micro("test");
	const subscriber = track.subscribe({ ranges: [{ order: "ascending" }] });
	const producer = new LegacyProducer(track, new LegacyFormat("video"));
	producer.encode(new Uint8Array([1]), Duration.micros(20_000), true);
	expect(() => producer.discontinuity(Duration.micros(10_000))).toThrow();
	producer.encode(new Uint8Array([2]), Duration.micros(30_000), false);
	producer.discontinuity(Duration.micros(35_000));
	producer.finish();
	const group = await subscriber.recvGroup();
	const timestamps = [];
	for (;;) {
		const frame = await group?.readFrame();
		if (!frame) break;
		timestamps.push(Varint.decode(frame.payload)[0]);
	}
	expect(timestamps).toEqual([20_000, 30_000]);
	expect(group?.end).toBe(35_000n);
});

test("Legacy Producer keeps the cadence after rejecting a backwards discontinuity", async () => {
	const track = micro("test");
	const subscriber = track.subscribe({ ranges: [{ order: "ascending" }] });
	const producer = new LegacyProducer(track, new LegacyFormat("video"));
	producer.encode(new Uint8Array([1]), Duration.micros(20_000), true);
	producer.encode(new Uint8Array([2]), Duration.micros(30_000), false);
	expect(() => producer.discontinuity(Duration.micros(10_000))).toThrow();
	producer.finish();
	const group = await subscriber.recvGroup();
	const timestamps = [];
	for (;;) {
		const frame = await group?.readFrame();
		if (!frame) break;
		timestamps.push(Varint.decode(frame.payload)[0]);
	}
	expect(timestamps).toEqual([20_000, 30_000]);
	expect(group?.end).toBe(40_000n);
});

test("Legacy Producer refuses a keyframe that rewinds the timeline", () => {
	const track = micro("test");
	const producer = new LegacyProducer(track, new LegacyFormat("video"));
	producer.encode(new Uint8Array([1]), Duration.micros(20_000), true);
	producer.encode(new Uint8Array([2]), Duration.micros(30_000), false);
	expect(() => producer.encode(new Uint8Array([3]), Duration.micros(0), true)).toThrow(
		"below the previous group start",
	);
	producer.finish();
});

/** Read every group a subscriber is served until `last`, as (sequence, [timestamp, payload size][]). */
async function readGroups(subscriber: Track.Subscriber, last: bigint) {
	const groups: [bigint, [number, number][]][] = [];
	for (;;) {
		const group = await subscriber.recvGroup();
		if (!group) throw new Error("track ended before the last group");
		const frames: [number, number][] = [];
		for (;;) {
			const frame = await group.readFrame();
			if (!frame) break;
			const [timestamp, payload] = Varint.decode(frame.payload);
			frames.push([timestamp, payload.byteLength]);
		}
		groups.push([group.start, frames]);
		if (group.start === last) return groups;
	}
}

test("Legacy Producer discontinuity marks the break with one empty frame at the live edge", async () => {
	const track = micro("test");
	const subscriber = replay(track);
	const producer = new LegacyProducer(track, new LegacyFormat("audio"));
	producer.encode(new Uint8Array([1]), Duration.micros(0), true);
	producer.encode(new Uint8Array([1]), Duration.micros(20_000), true);
	producer.discontinuity();
	producer.discontinuity(); // nothing new to mark
	producer.encode(new Uint8Array([1]), Duration.micros(5_000_000), true);
	producer.finish();

	// The marker can't start below the newest frame, so it starts just past the newest group.
	expect(await readGroups(subscriber, 5_000_000n)).toEqual([
		[0n, [[0, 1]]],
		[20_000n, [[20_000, 1]]],
		[20_001n, [[20_001, 0]]],
		[5_000_000n, [[5_000_000, 1]]],
	]);
});

test("Legacy Producer discontinuity marks the break at the caller's end", async () => {
	const track = micro("test");
	const subscriber = replay(track);
	const producer = new LegacyProducer(track, new LegacyFormat("video"));
	producer.encode(new Uint8Array([1]), Duration.micros(0), true);
	producer.discontinuity(Duration.micros(33_000));
	producer.finish();

	expect(await readGroups(subscriber, 33_000n)).toEqual([
		[0n, [[0, 1]]],
		[33_000n, [[33_000, 0]]],
	]);
});

test("Legacy Producer discontinuity writes no end estimated from the cadence", async () => {
	const track = micro("test");
	const subscriber = replay(track);
	const producer = new LegacyProducer(track, new LegacyFormat("video"));
	for (const [index, timestamp] of [0, 33_000, 66_000].entries()) {
		producer.encode(new Uint8Array([1]), Duration.micros(timestamp), index === 0);
	}
	producer.discontinuity();
	// The capture swap resumes sooner than one frame later: no end past it, so no rewind.
	producer.encode(new Uint8Array([1]), Duration.micros(80_000), true);
	producer.finish();

	expect(await readGroups(subscriber, 80_000n)).toEqual([
		[
			0n,
			[
				[0, 1],
				[33_000, 1],
				[66_000, 1],
			],
		],
		[66_001n, [[66_001, 0]]],
		[80_000n, [[80_000, 1]]],
	]);
});

test("Legacy Producer discontinuity marks nothing before any frame", async () => {
	const empty = micro("empty");
	new LegacyProducer(empty, new LegacyFormat("video")).discontinuity();
	expect(empty.largest()).toBeUndefined();
});

// An empty payload is data on a data track, so its marker is an object with no bytes, which reads
// as an end where the reader got to rather than as a gap.
test("Legacy Producer discontinuity on a data track reads as an end at the edge", async () => {
	const track = micro("data");
	const subscriber = replay(track);
	const producer = new LegacyProducer(track, new LegacyFormat("data"));
	producer.encode(new Uint8Array([1]), Duration.micros(0), true);
	producer.encode(new Uint8Array(), Duration.micros(20_000), true);
	producer.discontinuity();
	producer.encode(new Uint8Array([1]), Duration.micros(5_000_000), true);
	producer.finish();

	const consumer = new Consumer(subscriber, {
		format: new LegacyFormat("data"),
		delay: { max: Duration.millis(30_000) },
	});
	const items: string[] = [];
	for (let read = await consumer.next(); read; read = await consumer.next()) items.push(describe(read));
	expect(items).toEqual(["0", "20000", "end 20000", "5000000"]);
	consumer.close();
});

// A group's reach runs to its successor's first frame, so without the marker the group before a
// pause would stretch across the whole gap and read as live to anyone joining after the resume.
// A data track's marker is alone in its group, so one sharing it is refused rather than read as
// a break or dropped in silence.
test("Consumer refuses a data marker that shares its group", async () => {
	for (const second of [new Uint8Array(), encodeLegacyFrame(10_000, new Uint8Array([1]))]) {
		const track = micro("data");
		const consumer = new Consumer(replay(track), {
			format: new LegacyFormat("data"),
			delay: { max: Duration.millis(500) },
		});
		try {
			const group = hooks.appendEmpty(track, Time.Timestamp.fromMicros(0));
			group.writeFrame({ payload: new Uint8Array(), timestamp: Time.Timestamp.fromMicros(0) });
			group.writeFrame({ payload: second, timestamp: Time.Timestamp.fromMicros(10_000) });
			group.finish();
			// A finished track resolves the read instead of hanging when the reader fails to end.
			track.finish();
			track.close();
			await expect(nextFrame(consumer)).rejects.toThrow("shares its group");
		} finally {
			consumer.close();
			track.finish();
			track.close();
		}
	}
});

test("Legacy Producer discontinuity keeps pre-pause media from reading as live", async () => {
	const track = micro("test");
	const producer = new LegacyProducer(track, new LegacyFormat("video"));
	producer.encode(new Uint8Array([1]), Duration.micros(0), true);
	producer.encode(new Uint8Array([1]), Duration.micros(33_000), false);
	producer.discontinuity();
	producer.encode(new Uint8Array([1]), Duration.micros(5_000_000), true);
	producer.finish();

	const subscriber = track.subscribe({
		ranges: [{ start: { live: { min: null, max: Duration.millis(1_000) } }, order: "ascending" }],
	});
	expect((await readGroups(subscriber, 5_000_000n)).map(([start]) => start)).toEqual([33_001n, 5_000_000n]);
});

test("LegacyFormat throws on truncated input", () => {
	const format = new LegacyFormat("data");
	// A varint that indicates more bytes follow but is truncated
	expect(() => format.decode(new Uint8Array([0x80]))).toThrow();
});

// --- CmafFormat ---

test("CmafFormat decodes a valid keyframe segment", () => {
	const format = new CmafFormat(TEST_INIT);
	const segment = fragment("key");

	const result = format.decode(segment, at(0));

	expect(result).toHaveLength(1);
	expect(result[0].payload).toEqual(new Uint8Array([0xca, 0xfe]));
	expect(result[0].timestamp.asMicros()).toBe(0);
	expect(result[0].keyframe).toBe(true);
});

// Packagers flag every audio sample a sync sample. Reported as a keyframe, each would open
// its own group, so audio never decodes one: the consumer marks the group start instead.
test("CmafFormat never reports an audio keyframe", () => {
	const init = decodeInitSegment(fragment("audioInit"));
	expect(init.kind).toBe("audio");

	const format = new CmafFormat(init);
	const segment = fragment("audio");

	const result = format.decode(segment, at(0));
	expect(result).toHaveLength(1);
	expect(result[0].keyframe).toBe(false);
});

test("CMAF init rejects an unsupported track handler", () => {
	const init = fragment("audioInit");
	const offset = Buffer.from(init).indexOf("soun");
	expect(offset).toBeGreaterThanOrEqual(0);
	init.set(new TextEncoder().encode("text"), offset);
	expect(() => decodeInitSegment(init)).toThrow("Unsupported track handler: text");
});

test("CmafFormat decodes a delta frame segment", () => {
	const format = new CmafFormat(TEST_INIT);
	const segment = fragment("delta");

	const result = format.decode(segment, at(3000));

	expect(result).toHaveLength(1);
	expect(result[0].keyframe).toBe(false);
});

test("CmafFormat converts timescale units to microseconds", () => {
	const format = new CmafFormat(TEST_INIT);
	// 90000 timescale units = 1 second = 1_000_000 microseconds
	const segment = fragment("oneSecond");

	const result = format.decode(segment, at(TIMESCALE));
	expect(result[0].timestamp.asMicros()).toBe(1_000_000);
});

test("CmafFormat throws on corrupt segment", () => {
	const format = new CmafFormat(TEST_INIT);
	expect(() => format.decode(new Uint8Array([0x00, 0x01, 0x02]), at(0))).toThrow();
});

// --- Consumer ---

function encodeLegacy(timestamp: number): Uint8Array {
	const tsBytes = Varint.encode(timestamp);
	const payload = new Uint8Array([0xde, 0xad]);
	const data = new Uint8Array(tsBytes.byteLength + payload.byteLength);
	data.set(tsBytes, 0);
	data.set(payload, tsBytes.byteLength);
	return data;
}

// `stamp` is the transport timestamp, the container's own by default.
function writeGroupWithLegacyFrames(
	track: Track.Producer,
	sequence: bigint,
	timestamps: number[],
	stamp: (ts: number) => Time.Timestamp = (ts) => Time.Timestamp.fromMicros(ts),
) {
	const group = hooks.createEmpty(track, sequence);
	// A group's transport times never decrease, so a reordered frame rides at the newest one so
	// far, as the Legacy Producer stamps it; its payload keeps its own presentation time.
	let newest: number | undefined;
	for (const ts of timestamps) {
		newest = newest === undefined ? ts : Math.max(newest, ts);
		group.writeFrame({ payload: encodeLegacy(ts), timestamp: stamp(newest) });
	}
	group.finish();
}

function writeMarkerGroup(track: Track.Producer, sequence: bigint, timestamp: number) {
	const group = hooks.createEmpty(track, sequence);
	group.writeFrame({
		payload: encodeLegacyFrame(timestamp, new Uint8Array()),
		timestamp: Time.Timestamp.fromMicros(timestamp),
	});
	group.finish();
}

/** Read every frame deliverable without moving time, leaving the read that waits pending. */
async function drainFrames(consumer: Consumer): Promise<{ timestamp: number; group: bigint; keyframe: boolean }[]> {
	const frames: { timestamp: number; group: bigint; keyframe: boolean }[] = [];
	for (;;) {
		const result = await poll(consumer.next());
		if (result === "pending" || result === undefined) break;
		if (result.kind === "frame") {
			frames.push({
				timestamp: result.frame.timestamp.asMicros(),
				group: result.group,
				keyframe: result.frame.keyframe,
			});
		}
	}
	return frames;
}

/** An item as "gap <µs>+<µs>", a frame's µs, or "end <µs>". */
function describe(read: Read): string {
	if (read.kind === "gap") return `gap ${read.timestamp.asMicros()}+${read.duration.asMicros()}`;
	if (read.kind === "end") return `end ${read.end.asMicros()}`;
	return `${read.frame.timestamp.asMicros()}`;
}

/** The frame a read carries, failing on anything else. */
function frameOf(read: Read | string | undefined): Frame {
	if (typeof read !== "object" || read.kind !== "frame")
		throw new Error(`expected a frame, got ${JSON.stringify(read)}`);
	return read.frame;
}

test("Consumer delivers frames from a single group, finished once it ends", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("data"),
		delay: { max: Duration.millis(500) },
	});

	// The end is declared while the group below it is still arriving, and the track stays open
	// serving its cache: finished waits for the group, not for a release or for the reader.
	const group = hooks.createEmpty(track, 0n);
	group.writeFrame({ payload: encodeLegacy(0), timestamp: Time.Timestamp.fromMicros(0) });
	track.finish();
	expect(frameOf(await poll(consumer.next())).timestamp.asMicros()).toBe(0);
	expect(consumer.finished.peek()).toBe(false);
	group.writeFrame({ payload: encodeLegacy(33_000), timestamp: Time.Timestamp.fromMicros(33_000) });
	group.finish();
	await flush();
	expect(consumer.finished.peek()).toBe(true);

	const frames = await drainFrames(consumer);
	expect(frames).toHaveLength(1);
	expect(frames[0].timestamp).toBe(33_000);
	consumer.close();
	track.close();

	// Closing with a group still arriving abandons it, so the consumer never reads as finished.
	const other = new Track.Producer("other", { timescale: Time.Timescale.MICRO, maxAge: null });
	const abandoned = new Consumer(replay(other), {
		format: new LegacyFormat("data"),
		delay: { max: Duration.millis(500) },
	});
	hooks.createEmpty(other, 0n).writeFrame({ payload: encodeLegacy(0), timestamp: Time.Timestamp.fromMicros(0) });
	other.finish();
	expect(frameOf(await poll(abandoned.next())).timestamp.asMicros()).toBe(0);
	abandoned.close();
	await flush();
	expect(abandoned.finished.peek()).toBe(false);
	other.close();
});

test("Consumer forces keyframe true at index 0", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("data"),
		delay: { max: Duration.millis(500) },
	});

	writeGroupWithLegacyFrames(track, 0n, [0, 33_000]);
	track.finish();
	track.close();

	const frames = await drainFrames(consumer);
	expect(frames[0].keyframe).toBe(true);
	expect(frames[1].keyframe).toBe(false);
	consumer.close();
});

test("Consumer index spans MoQ frames for keyframe detection", async () => {
	// Custom format that returns 3 samples per MoQ frame, all keyframe: false
	const multiFormat: ContainerFormat = {
		decode(_frame: Uint8Array): Frame[] {
			return [
				{ payload: new Uint8Array([1]), timestamp: Duration.micros(0), keyframe: false },
				{ payload: new Uint8Array([2]), timestamp: Duration.micros(33_000), keyframe: false },
				{ payload: new Uint8Array([3]), timestamp: Duration.micros(66_000), keyframe: false },
			];
		},
	};

	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), { format: multiFormat, delay: { max: Duration.millis(500) } });

	const group = hooks.createEmpty(track, 0n);
	group.writeFrame({ payload: new Uint8Array([0x01]), timestamp: Time.Timestamp.fromInstant(now()) }); // first MoQ frame → 3 samples
	group.writeFrame({ payload: new Uint8Array([0x02]), timestamp: Time.Timestamp.fromInstant(now()) }); // second MoQ frame → 3 samples
	group.finish();
	track.finish();
	track.close();

	const frames = await drainFrames(consumer);
	expect(frames).toHaveLength(6);
	// Only index 0 is keyframe, rest are false
	expect(frames.map((f) => f.keyframe)).toEqual([true, false, false, false, false, false]);
	consumer.close();
});

// A malformed payload is not loss: the reader ends with the decode error where it sits, after the
// frames ahead of it, instead of reading the rest of the track as if the group were cut short.
for (const [where, payloads] of [
	["at the head of a group", [0xff, 0x01]],
	["mid-group", [0x01, 0xff, 0x02]],
] as const) {
	test(`Consumer ends the reader on a decode error ${where}`, async () => {
		// 0xFF in the first byte signals the format to throw, which keeps this deterministic
		// when groups decode in parallel.
		const failingFormat: ContainerFormat = {
			decode(frame: Uint8Array): Frame[] {
				if (frame[0] === 0xff) throw new Error("malformed");
				return [{ payload: frame, timestamp: Duration.micros(frame[0]), keyframe: false }];
			},
		};

		const track = hooks.pendingTrack("test");
		const consumer = new Consumer(replay(track), { format: failingFormat, delay: { max: Duration.millis(500) } });

		const g0 = hooks.createEmpty(track, 0n);
		for (const byte of payloads)
			g0.writeFrame({ payload: new Uint8Array([byte]), timestamp: Time.Timestamp.fromMicros(0) });
		g0.finish();

		// A later group that decodes cleanly is never reached.
		const g1 = hooks.createEmpty(track, 1n);
		g1.writeFrame({ payload: new Uint8Array([0x04]), timestamp: Time.Timestamp.fromMicros(1) });
		g1.finish();
		track.finish();
		track.close();

		const frames: number[] = [];
		const read = async () => {
			for (;;) {
				const result = await consumer.next();
				if (!result) return result;
				if (result.kind === "frame") frames.push(result.frame.timestamp.asMicros());
			}
		};
		await expect(read()).rejects.toThrow("malformed");
		expect(frames).toEqual(payloads.slice(0, payloads.indexOf(0xff)));
		consumer.close();
	});
}

// A step onto a group whose first payload failed to decode raises the error rather than waiting for a
// timestamp that frame will never give, while the group's other frames are still unread.
test("Consumer raises a decode error at the head of an open group past a hole", async () => {
	const failingFormat: ContainerFormat = {
		decode(frame: Uint8Array): Frame[] {
			if (frame[0] === 0xff) throw new Error("malformed");
			return [{ payload: frame, timestamp: Duration.micros(frame[0]), keyframe: false }];
		},
	};
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), { format: failingFormat, delay: { max: Duration.millis(500) } });

	const g0 = hooks.createEmpty(track, 0n);
	g0.writeFrame({ payload: new Uint8Array([0x01]), timestamp: Time.Timestamp.fromMicros(1) });
	g0.finish();
	expect(await consumer.next()).toMatchObject({ kind: "frame", group: 0n });

	// A sparse key the live local track never declared the keys below skipped, left open.
	const g10 = hooks.createEmpty(track, 10n);
	g10.writeFrame({ payload: new Uint8Array([0xff]), timestamp: Time.Timestamp.fromMicros(2) });
	g10.writeFrame({ payload: new Uint8Array([0x03]), timestamp: Time.Timestamp.fromMicros(3) });

	let settled = "hung";
	consumer.next().then(
		() => {
			settled = "read";
		},
		(err: Error) => {
			settled = err.message;
		},
	);
	await clock.advance(Duration.millis(100));
	expect(settled).toBe("malformed");
	consumer.close();
	track.close();
});

// Errors come in delivery order, so a decode error waits behind the items ahead of it, a gap included.
test("Consumer delivers everything ahead of a decode error", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("data"),
		delay: { max: Duration.millis(10_000) },
	});

	writeGroupWithLegacyFrames(track, 0n, [0]);
	writeGroupWithLegacyFrames(track, 2n, [100_000]);
	const malformed = hooks.createEmpty(track, 3n);
	// A truncated timestamp varint.
	malformed.writeFrame({ payload: new Uint8Array([0x80]), timestamp: Time.Timestamp.fromMicros(200_000) });
	malformed.finish();
	track.finish();
	track.close();

	const items: string[] = [];
	const read = async () => {
		for (let item = await consumer.next(); item; item = await consumer.next()) items.push(describe(item));
	};
	await expect(read()).rejects.toThrow("buffer too short");
	expect(items).toEqual(["0", "gap 0+100000", "100000"]);
	consumer.close();
});

// Groups decode in parallel, so a later group's failure must not replace the error the reader ended with.
test("Consumer keeps the first of several decode errors", async () => {
	const failingFormat: ContainerFormat = {
		decode(frame: Uint8Array): Frame[] {
			throw new Error(`malformed ${frame[0]}`);
		},
	};

	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), { format: failingFormat, delay: { max: Duration.millis(500) } });

	for (const sequence of [0n, 1n]) {
		const group = hooks.createEmpty(track, sequence);
		group.writeFrame({
			payload: new Uint8Array([Number(sequence)]),
			timestamp: Time.Timestamp.fromMicros(Number(sequence)),
		});
		group.finish();
	}
	track.finish();
	track.close();
	await flush();

	await expect(consumer.next()).rejects.toThrow("malformed 0");
	await expect(consumer.next()).rejects.toThrow("malformed 0");
	consumer.close();
});

// An error ends the reader, so nothing keeps reading, decoding, or holding the groups still open.
test("Consumer releases its open groups when an error ends it", async () => {
	let resolveOpen!: () => void;
	const open = new Promise<void>((resolve) => {
		resolveOpen = resolve;
	});
	const failingFormat: ContainerFormat = {
		decode(frame: Uint8Array): Frame[] {
			if (frame[0] === 0xff) throw new Error("malformed");
			if (frame[0] === 0x01) resolveOpen();
			return [{ payload: frame, timestamp: Duration.micros(frame[0]), keyframe: false }];
		},
	};

	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), { format: failingFormat, delay: { max: Duration.millis(500) } });

	const malformed = hooks.createEmpty(track, 0n);
	malformed.writeFrame({ payload: new Uint8Array([0xff]), timestamp: Time.Timestamp.fromMicros(0) });
	malformed.finish();
	const later = hooks.createEmpty(track, 1n);
	later.writeFrame({ payload: new Uint8Array([0x01]), timestamp: Time.Timestamp.fromMicros(1) });
	await open;
	expect(later.demand().wanted.peek()).toBe(true);

	await expect(consumer.next()).rejects.toThrow("malformed");
	expect(later.demand().wanted.peek()).toBe(false);
	consumer.close();
});

// A transport reset is loss: frames decoded before it are kept and the cut tail reads as a gap.
test("Consumer keeps frames decoded before a group reset (truncated GoP)", async () => {
	// Reset only once both frames are decoded: a reset discards whatever is still unread.
	const format = new LegacyFormat("data");
	const decode = format.decode.bind(format);
	let decodes = 0;
	let resolveDecoded!: () => void;
	const decoded = new Promise<void>((resolve) => {
		resolveDecoded = resolve;
	});
	format.decode = (frame) => {
		const frames = decode(frame);
		if (++decodes === 2) resolveDecoded();
		return frames;
	};

	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), { format, delay: { max: Duration.millis(500) } });

	const g0 = hooks.createEmpty(track, 0n);
	for (const timestamp of [1, 2]) {
		g0.writeFrame({
			payload: encodeLegacyFrame(timestamp, new Uint8Array([1])),
			timestamp: Time.Timestamp.fromMicros(timestamp),
		});
	}
	await decoded;
	hooks.abortGroup(g0, new NetError.Stream(StreamCode.Cancel));

	writeGroupWithLegacyFrames(track, 1n, [4]);
	track.finish();
	track.close();

	const items: string[] = [];
	for (let read = await consumer.next(); read; read = await consumer.next()) items.push(describe(read));
	expect(items).toEqual(["1", "2", "gap 2+2", "4"]);
	consumer.close();
});

test("Consumer close returns undefined from next()", async () => {
	const track = new Track.Producer("test", {});
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("data"),
		delay: { max: Duration.millis(500) },
	});

	const promise = consumer.next();
	consumer.close();

	const result = await promise;
	expect(result).toBeUndefined();
});

test("Consumer throws on concurrent next() calls", async () => {
	const track = new Track.Producer("test", {});
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("data"),
		delay: { max: Duration.millis(500) },
	});

	// First call blocks waiting for data
	void consumer.next();

	// Second call should throw
	expect(() => consumer.next()).toThrow("multiple calls to next not supported");
	consumer.close();
});

test("Consumer skips groups via PTS-span when over the max delay", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	// Zero max delay = skip everything that's not the latest
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("data"),
		delay: { max: Duration.millis(0) },
	});

	// Write groups with increasing timestamps. With a 0 max delay, any PTS span > 0 triggers skip.
	writeGroupWithLegacyFrames(track, 0n, [0]);
	writeGroupWithLegacyFrames(track, 1n, [100_000]);
	writeGroupWithLegacyFrames(track, 2n, [200_000]);
	track.finish();
	track.close();

	const frames = await drainFrames(consumer);
	// With a zero max delay, the consumer should skip to the latest group
	const groups = [...new Set(frames.map((f) => f.group))];
	expect(groups.at(-1)).toBe(2n);
	consumer.close();
});

test("Consumer measures arrivals as they land", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(track.subscribe(), {
		format: new LegacyFormat("audio"),
		delay: { max: Duration.millis(5000) },
	});
	const next = new Track.Producer("next", { timescale: Time.Timescale.MICRO, maxAge: null });

	try {
		// Nothing observed yet: the cold-start estimate.
		expect(consumer.spread.peek()).toEqual(Duration.millis(40));

		// Groups arriving exactly as fast as their media, across nine resample intervals. Nothing is
		// late, so the evidence pulls the estimate down from the cold start.
		for (let i = 0; i < 10; i++) {
			writeGroupWithLegacyFrames(track, BigInt(i), [i * 520_000]);
			await clock.advance(Duration.millis(520));
		}
		expect(consumer.spread.peek().asMillis()).toBeLessThan(40);

		// A replacement on the same path continues the estimate rather than restarting cold.
		const replacement = new Consumer(next.subscribe(), {
			format: new LegacyFormat("audio"),
			delay: { max: Duration.millis(5000) },
			predecessor: consumer,
		});
		expect(replacement.spread.peek()).toEqual(consumer.spread.peek());
		replacement.close();
	} finally {
		track.finish();
		track.close();
		consumer.close();
		next.finish();
		next.close();
	}
});

test("Consumer does not relax its measurement across a declared silence", async () => {
	// Two identical paths, except that one publisher declares its silence and the other just stops.
	const declared = micro("declared");
	const undeclared = micro("undeclared");
	const options = { format: new LegacyFormat("audio"), delay: { max: Duration.millis(5000) } };
	const quiet = new Consumer(declared.subscribe(), options);
	const lapsed = new Consumer(undeclared.subscribe(), options);
	const producers = [new LegacyProducer(declared, options.format), new LegacyProducer(undeclared, options.format)];
	const payload = new Uint8Array([1]);
	let media = 0;
	const send = async (count: number) => {
		for (let i = 0; i < count; i++) {
			for (const producer of producers) producer.encode(payload, Duration.micros(media * 1000), true);
			media += 520;
			await clock.advance(Duration.millis(520));
		}
	};

	try {
		// Arrivals exactly as fast as their media until the cold-start prior is spent.
		await send(40);
		const settled = quiet.spread.peek();
		expect(lapsed.spread.peek()).toEqual(settled);

		// A minute of silence on both, declared on one.
		producers[0].discontinuity();
		media += 60_000;
		await clock.advance(Duration.millis(60_000));
		await send(2);

		expect(quiet.spread.peek()).toEqual(settled);
		expect(lapsed.spread.peek().gt(settled)).toBe(true);
	} finally {
		for (const track of [declared, undeclared]) {
			track.finish();
			track.close();
		}
		quiet.close();
		lapsed.close();
	}
});

// --- Ordering ---

test("Consumer delivers groups in sequence order regardless of arrival order", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("data"),
		delay: { max: Duration.millis(500) },
	});

	writeGroupWithLegacyFrames(track, 2n, [60_000]);
	writeGroupWithLegacyFrames(track, 0n, [0]);
	writeGroupWithLegacyFrames(track, 1n, [30_000]);
	track.finish();
	track.close();

	await flush();

	const frames = await drainFrames(consumer);
	expect(frames).toHaveLength(3);
	expect(frames[0].group).toBe(0n);
	expect(frames[1].group).toBe(1n);
	expect(frames[2].group).toBe(2n);
	consumer.close();
});

// What lies below the cursor is already covered by the gap that moved it, or was never read, so a
// group arriving there is never delivered and adds no gap. Mirrors Rust's consumer.
test("Consumer drops a group that arrives below the cursor", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("data"),
		delay: { max: Duration.millis(500) },
	});

	// Group 5 arrives first, and delivery starts there: the track reports no start.
	writeGroupWithLegacyFrames(track, 5n, [100_000]);
	expect((await nextFrame(consumer))?.group).toBe(5n);

	// Group 3 lands behind the cursor, and group 6 ahead of it.
	writeGroupWithLegacyFrames(track, 3n, [0]);
	writeGroupWithLegacyFrames(track, 6n, [200_000]);
	track.finish();
	track.close();

	const reads: string[] = [];
	for (;;) {
		const read = await consumer.next();
		if (!read) break;
		reads.push(read.kind === "frame" ? `${read.group}` : read.kind);
	}
	expect(reads).toEqual(["6"]);
	consumer.close();
});

// --- Group.Producer boundary signals ---

test("Consumer next() yields no gap before the first frame", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("data"),
		delay: { max: Duration.millis(500) },
	});

	writeGroupWithLegacyFrames(track, 0n, [0, 33_000]);
	writeGroupWithLegacyFrames(track, 1n, [66_000]);
	track.finish();
	track.close();

	await flush();

	const seen: string[] = [];
	for (;;) {
		const result = await poll(consumer.next());
		if (result === "pending" || result === undefined) break;
		seen.push(describe(result));
	}

	expect(seen).toEqual(["0", "33000", "66000"]);
	consumer.close();
});

test("Consumer reads nothing after close, even the frame a gap was returned ahead of", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("audio"),
		delay: { max: Duration.millis(0) },
	});

	writeGroupWithLegacyFrames(track, 0n, [0]);
	await flush();
	expect(frameOf(await consumer.next()).timestamp.asMicros()).toBe(0);

	// Group 1 never arrives, so group 2's frame is deferred behind a gap.
	writeGroupWithLegacyFrames(track, 2n, [100_000]);
	await flush();
	expect(await consumer.next()).toEqual({
		kind: "gap",
		timestamp: Duration.micros(0),
		duration: Duration.micros(100_000),
	});

	consumer.close();
	expect(await consumer.next()).toBeUndefined();
	track.finish();
	track.close();
});

test("LOC preserves Opus packet duration across pre-skip", () => {
	const format = new Loc.Format(
		AudioConfigSchema.parse({ codec: "opus", sampleRate: 48_000, numberOfChannels: 1, container: { kind: "loc" } }),
	);
	const [packet] = format.decode(encodeLocFrame(0, new Uint8Array([0xf8, 0xff, 0xfe])));
	expect(packet.duration).toEqual(Duration.millis(20));
});

test("Consumer reports an audio end between media and the codec drain", async () => {
	const track = micro("audio");
	const consumer = new Consumer(track.subscribe(), { format: new LegacyFormat("audio") });
	const group = hooks.createEmpty(track, 0n);
	for (const [timestamp, payload] of [
		[0, [1]],
		[25_000, []],
		[20_000, [2]],
	] as const) {
		group.writeFrame({
			payload: encodeLegacyFrame(timestamp, new Uint8Array(payload)),
			timestamp: Time.Timestamp.fromMicros(0),
		});
	}
	group.finish();
	track.finish();
	track.close();
	await flush();
	expect(frameOf(await consumer.next()).timestamp.asMicros()).toBe(0);
	expect(await consumer.next()).toEqual({ kind: "end", group: 0n, end: Duration.micros(25_000) });
	expect(frameOf(await consumer.next()).timestamp.asMicros()).toBe(20_000);
	expect(await consumer.next()).toBeUndefined();
	consumer.close();
});

test("Consumer keeps a trailing duration marker internal", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(track.subscribe(), {
		format: new LegacyFormat("video"),
		delay: { max: Duration.millis(500) },
	});

	const group = hooks.createEmpty(track, 0n);
	group.writeFrame({
		payload: encodeLegacyFrame(0, new Uint8Array([0xde, 0xad])),
		timestamp: Time.Timestamp.fromInstant(now()),
	});
	group.writeFrame({
		payload: encodeLegacyFrame(33_000, new Uint8Array()),
		timestamp: Time.Timestamp.fromInstant(now()),
	});
	group.finish();
	track.finish();
	track.close();
	await flush();

	const media = frameOf(await consumer.next());
	expect(media.payload).toEqual(new Uint8Array([0xde, 0xad]));
	expect(media.keyframe).toBe(true);
	expect(media.duration).toBeUndefined();
	// The marker is the frame's duration, not an item.
	expect(await consumer.next()).toBeUndefined();
	consumer.close();
});

test("Consumer reads a leading marker as an end and keeps the first media keyframe", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(track.subscribe(), {
		format: new LegacyFormat("video"),
		delay: { max: Duration.millis(500) },
	});

	const group = hooks.createEmpty(track, 0n);
	group.writeFrame({
		payload: encodeLegacyFrame(20_000, new Uint8Array()),
		timestamp: Time.Timestamp.fromInstant(now()),
	});
	group.writeFrame({
		payload: encodeLegacyFrame(20_000, new Uint8Array([0xde, 0xad])),
		timestamp: Time.Timestamp.fromInstant(now()),
	});
	group.finish();
	track.finish();
	track.close();

	expect(await consumer.next()).toEqual({ kind: "end", group: 0n, end: Duration.micros(20_000) });
	const media = frameOf(await consumer.next());
	expect(media.payload).toEqual(new Uint8Array([0xde, 0xad]));
	expect(media.keyframe).toBe(true);
	expect(media.duration).toBeUndefined();
	consumer.close();
});

test("Consumer reads an empty LOC payload as the frame's duration", async () => {
	const track = micro("test");
	writeLoc(track, [
		[
			[0, [0xde, 0xad]],
			[33_000, []],
			[66_000, []],
		],
	]);

	const consumer = new Consumer(replay(track), {
		format: new Loc.Format("video"),
		delay: { max: Duration.millis(500) },
	});
	await flush();
	const media = frameOf(await consumer.next());
	expect(media.payload).toEqual(new Uint8Array([0xde, 0xad]));
	expect(media.duration).toBeUndefined();
	expect(await consumer.next()).toBeUndefined();
	consumer.close();
});

test("Consumer passes over LOC duration markers", async () => {
	const track = micro("test");
	writeLoc(track, [
		[
			[0, [0xde, 0xad]],
			[10_000, [0xbe, 0xef]],
			[19_999, []],
		],
		[
			[20_000, [0xca, 0xfe]],
			[30_000, []],
		],
	]);

	const consumer = new Consumer(replay(track), {
		format: new Loc.Format("video"),
		delay: { max: Duration.millis(500) },
	});
	await flush();
	const first = frameOf(await consumer.next());
	expect(first.payload).toEqual(new Uint8Array([0xde, 0xad]));
	expect(first.keyframe).toBe(true);
	expect(frameOf(await consumer.next()).payload).toEqual(new Uint8Array([0xbe, 0xef]));
	const next = frameOf(await consumer.next());
	expect(next.payload).toEqual(new Uint8Array([0xca, 0xfe]));
	expect(next.keyframe).toBe(true);
	expect(await consumer.next()).toBeUndefined();
	consumer.close();
});

test("Consumer preserves empty Legacy and LOC data frames", async () => {
	for (const kind of ["legacy", "loc"]) {
		const track = micro("data");
		if (kind === "legacy") {
			const producer = new LegacyProducer(track, new LegacyFormat("data"));
			producer.encode(new Uint8Array(), Duration.micros(0), true);
			producer.finish();
		} else {
			writeLoc(track, [[[0, []]]]);
		}
		const format = kind === "legacy" ? new LegacyFormat("data") : new Loc.Format();
		const consumer = new Consumer(replay(track), { format, delay: { max: Duration.millis(500) } });
		const frame = frameOf(await consumer.next());
		expect(frame.payload).toEqual(new Uint8Array());
		expect(frame.keyframe).toBe(true);
		consumer.close();
	}
});

// --- Malformed rewind ---

/** Read until the next media frame, passing over gaps and ends. */
async function nextFrame(consumer: Consumer) {
	for (;;) {
		const result = await consumer.next();
		if (!result || result.kind === "frame") return result;
	}
}

// The track refuses a group whose first transport timestamp doesn't pass the one before, so these
// rewind only the container's own timestamps, under transport stamps that rise in write order.
let wall = 0;
const wallClock = () => Time.Timestamp.fromMicros(++wall);

test("Consumer aborts a group below the previous group start", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("data"),
		delay: { max: Duration.millis(30_000) },
	});

	writeGroupWithLegacyFrames(track, 0n, [10_000_000], wallClock);
	writeGroupWithLegacyFrames(track, 1n, [0, 100_000], wallClock);
	await flush();

	expect((await nextFrame(consumer))?.frame?.timestamp.asMicros()).toBe(10_000_000);
	await expect(nextFrame(consumer)).rejects.toThrow("below the previous group start");

	consumer.close();
});

// A later group's rewind does not mask an earlier group's decode error.
test("Consumer throws the first error in delivery order", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("data"),
		delay: { max: Duration.millis(30_000) },
	});

	writeGroupWithLegacyFrames(track, 0n, [10_000_000], wallClock);
	const malformed = hooks.createEmpty(track, 1n);
	// A truncated timestamp varint.
	malformed.writeFrame({ payload: new Uint8Array([0x80]), timestamp: wallClock() });
	malformed.finish();
	writeGroupWithLegacyFrames(track, 2n, [0, 100_000], wallClock);
	track.finish();
	track.close();

	expect((await nextFrame(consumer))?.frame?.timestamp.asMicros()).toBe(10_000_000);
	await expect(nextFrame(consumer)).rejects.toThrow("buffer too short");
	consumer.close();
});

// One payload can decode to several samples (a CMAF fragment). A latency skip that drops the group
// still checks every sample in it, not only those before the one that made the skip eligible.
test("Consumer checks a whole decoded batch before a skip drops its group", async () => {
	const decoded = new Map<number, () => void>();
	const decodes = (timestamp: number) => new Promise<void>((resolve) => decoded.set(timestamp, resolve));
	const later = decodes(3_000_000);
	const rewound = decodes(0);
	// Each payload is a JSON array of sample timestamps.
	const batchFormat: ContainerFormat = {
		decode(frame: Uint8Array): Frame[] {
			const timestamps = JSON.parse(new TextDecoder().decode(frame)) as number[];
			for (const timestamp of timestamps) decoded.get(timestamp)?.();
			return timestamps.map((timestamp) => ({
				payload: frame,
				timestamp: Duration.micros(timestamp),
				keyframe: true,
			}));
		},
	};
	const write = (sequence: bigint, timestamps: number[]) => {
		const group = hooks.createEmpty(track, sequence);
		// Transport stamps follow the sequence, so a lower group may land after a higher one.
		group.writeFrame({
			payload: new TextEncoder().encode(JSON.stringify(timestamps)),
			timestamp: Time.Timestamp.fromMicros(Number(sequence) * 1000),
		});
		return group;
	};

	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), { format: batchFormat, delay: { max: Duration.millis(500) } });

	write(0n, [1_000_000]).finish();
	expect((await nextFrame(consumer))?.frame?.timestamp.asMicros()).toBe(1_000_000);

	// Its first sample is fine; the second rewinds below the delivered group's start.
	write(2n, [2_000_000, 0]).finish();
	await rewound;
	// The newer group stays open, so the older one is the oldest buffered group and too old to wait
	// for. Read only once the skip has dropped it, before the newer group's frame is delivered.
	const newest = write(3n, [3_000_000]);
	await later;
	newest.finish();
	track.finish();
	track.close();

	const read = async () => {
		while (await consumer.next());
	};
	await expect(read()).rejects.toThrow("below the previous group start");
	consumer.close();
});

test("Consumer aborts a rewind carried by a later arrival", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("data"),
		delay: { max: Duration.millis(30_000) },
	});

	writeGroupWithLegacyFrames(track, 0n, [10_000_000], wallClock);
	await flush();
	expect((await nextFrame(consumer))?.frame?.timestamp.asMicros()).toBe(10_000_000);

	const pending = nextFrame(consumer);
	await flush();
	writeGroupWithLegacyFrames(track, 1n, [0, 100_000], wallClock);

	await expect(pending).rejects.toThrow("below the previous group start");

	consumer.close();
});

// Decode order dips below presentation order inside every group with B-frames. That is not a
// rewind, so the detector compares against the previous group's start.
test("Consumer treats B-frame reordering within a group as continuous", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("data"),
		delay: { max: Duration.millis(30_000) },
	});

	writeGroupWithLegacyFrames(track, 0n, [0, 66_000, 33_000]);
	await flush();
	for (const timestamp of [0, 66_000, 33_000]) {
		expect(frameOf(await consumer.next()).timestamp.asMicros()).toBe(timestamp);
	}

	// The cursor is now on group 1, whose own frames reorder the same way.
	writeGroupWithLegacyFrames(track, 1n, [100_000, 166_000, 133_000]);
	await flush();
	for (const timestamp of [100_000, 166_000, 133_000]) {
		// Read directly: a gap here would fail the frame check.
		expect(frameOf(await consumer.next()).timestamp.asMicros()).toBe(timestamp);
	}

	consumer.close();
});

test("Consumer accepts open-GOP leading pictures above the previous group", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("data"),
		delay: { max: Duration.millis(30_000) },
	});

	writeGroupWithLegacyFrames(track, 0n, [0, 33_000]);
	writeGroupWithLegacyFrames(track, 1n, [66_000, 50_000]);
	await flush();
	for (const timestamp of [0, 33_000, 66_000, 50_000]) {
		expect(frameOf(await consumer.next()).timestamp.asMicros()).toBe(timestamp);
	}

	consumer.close();
});

test("an adjacent audio group's own frames cannot evict a readable tail", async () => {
	const track = micro("audio");
	const format = new LegacyFormat("audio");
	const consumer = new Consumer(replay(track), { format, delay: { max: Duration.millis(60) } });
	const producer = new LegacyProducer(track, format);
	const write = (ms: number) => producer.encode(new Uint8Array([0x08]), Duration.millis(ms), ms % 100 === 0);
	try {
		write(0);
		expect(frameOf(await consumer.next()).timestamp).toEqual(Duration.ZERO);
		// The decoder is busy as two 100 ms groups arrive. The successor alone spans 80 ms.
		for (let ms = 20; ms < 200; ms += 20) write(ms);
		await flush();
		for (let ms = 20; ms < 200; ms += 20) {
			expect(await consumer.next()).toMatchObject({ kind: "frame", frame: { timestamp: Duration.millis(ms) } });
		}

		// A later boundary still sheds a real backlog, leaving the last two groups.
		for (let ms = 200; ms <= 400; ms += 20) write(ms);
		await flush();
		expect(await consumer.next()).toEqual({
			kind: "gap",
			timestamp: Duration.millis(180),
			duration: Duration.millis(120),
		});
		expect(frameOf(await consumer.next()).timestamp).toEqual(Duration.millis(300));
	} finally {
		consumer.close();
		producer.finish();
	}
});

test.each(["media", "wall"])("a blocked audio tail still expires at the %s clock budget", async (by) => {
	const track = micro("audio");
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("audio"),
		delay: { max: Duration.millis(60) },
	});
	const first = hooks.createEmpty(track, 0n);
	try {
		first.writeFrame({ payload: encodeLegacy(0), timestamp: Time.Timestamp.fromMicros(0) });
		expect(frameOf(await consumer.next()).timestamp).toEqual(Duration.ZERO);
		// One more packet landed, then the group stalls. Its successor may already be due
		// when the decoder asks for that packet.
		first.writeFrame({ payload: encodeLegacy(20_000), timestamp: Time.Timestamp.fromMicros(20_000) });
		writeGroupWithLegacyFrames(track, 1n, by === "media" ? [100_000, 160_000] : [100_000, 140_000]);
		await flush();
		expect(frameOf(await consumer.next()).timestamp).toEqual(Duration.millis(20));
		const next = consumer.next();
		if (by === "wall") {
			await clock.advance(Duration.millis(59));
			expect(await poll(next)).toBe("pending");
			await clock.advance(Duration.millis(1));
		}
		expect(await poll(next)).toEqual({
			kind: "gap",
			timestamp: Duration.millis(20),
			duration: Duration.millis(80),
		});
		expect(frameOf(await consumer.next()).timestamp).toEqual(Duration.millis(100));
	} finally {
		consumer.close();
		first.finish();
		track.close();
	}
});

// A delivered group still awaiting its done result holds no unread media, so retiring it for
// the max delay loses nothing.
test("Consumer reads no gap when retiring a fully delivered group", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("audio"),
		delay: { max: Duration.millis(150) },
	});

	writeGroupWithLegacyFrames(track, 0n, [0]);
	await flush();
	expect(frameOf(await consumer.next()).timestamp.asMicros()).toBe(0);

	writeGroupWithLegacyFrames(track, 1n, [100_000]);
	writeGroupWithLegacyFrames(track, 2n, [200_000]);
	await flush();

	// Read directly: a gap here would fail the frame check.
	expect(frameOf(await consumer.next()).timestamp.asMicros()).toBe(100_000);

	consumer.close();
});

// An unread trailing endpoint carries no media, so retiring its group loses nothing.
test("Consumer reads no gap when retiring a group holding only its endpoint", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("video"),
		delay: { max: Duration.millis(150) },
	});

	const group = hooks.createEmpty(track, 0n);
	group.writeFrame({ payload: encodeLegacy(0), timestamp: Time.Timestamp.fromMicros(0) });
	group.writeFrame({
		payload: encodeLegacyFrame(33_000, new Uint8Array()),
		timestamp: Time.Timestamp.fromMicros(33_000),
	});
	group.finish();
	await flush();
	expect(frameOf(await consumer.next()).timestamp.asMicros()).toBe(0);

	writeGroupWithLegacyFrames(track, 1n, [100_000]);
	writeGroupWithLegacyFrames(track, 2n, [200_000]);
	await flush();

	expect(frameOf(await consumer.next()).timestamp.asMicros()).toBe(100_000);

	consumer.close();
});

// A truncated group lost its tail, so retiring it for the max delay is a gap even when the
// next group is adjacent.
test("Consumer reads a gap when retiring a truncated group", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("audio"),
		delay: { max: Duration.millis(150) },
	});

	const group = hooks.createEmpty(track, 0n);
	group.writeFrame({ payload: encodeLegacy(0), timestamp: Time.Timestamp.fromMicros(0) });
	await flush();
	expect(frameOf(await consumer.next()).timestamp.asMicros()).toBe(0);

	hooks.abortGroup(group, new NetError.Stream(StreamCode.Cancel));
	writeGroupWithLegacyFrames(track, 1n, [100_000]);
	writeGroupWithLegacyFrames(track, 2n, [200_000]);
	await flush();

	// Legacy carries no duration, so the gap starts at the last frame read.
	expect(await consumer.next()).toEqual({
		kind: "gap",
		timestamp: Duration.micros(0),
		duration: Duration.micros(100_000),
	});
	expect(frameOf(await consumer.next()).timestamp.asMicros()).toBe(100_000);

	consumer.close();
});

// An open group may still have a tail in flight, so adjacency proves nothing when it is retired.
test("Consumer reads a gap when retiring an open group", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("audio"),
		delay: { max: Duration.millis(150) },
	});

	const group = hooks.createEmpty(track, 0n);
	group.writeFrame({ payload: encodeLegacy(0), timestamp: Time.Timestamp.fromMicros(0) });
	await flush();
	expect(frameOf(await consumer.next()).timestamp.asMicros()).toBe(0);

	// Group 1 starts a whole budget behind the newest content, so the open group is retired.
	writeGroupWithLegacyFrames(track, 1n, [100_000]);
	writeGroupWithLegacyFrames(track, 2n, [250_000]);
	await flush();

	// Legacy carries no duration, so the gap starts at the last frame read.
	expect(await consumer.next()).toEqual({
		kind: "gap",
		timestamp: Duration.micros(0),
		duration: Duration.micros(100_000),
	});
	expect(frameOf(await consumer.next()).timestamp.asMicros()).toBe(100_000);

	group.finish();
	consumer.close();
});

// --- Buffered signal ---

test("Consumer buffered signal updates as frames arrive", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("data"),
		delay: { max: Duration.millis(500) },
	});

	expect(consumer.buffered.peek()).toEqual([]);

	writeGroupWithLegacyFrames(track, 0n, [0, 33_000]);
	writeGroupWithLegacyFrames(track, 1n, [66_000, 99_000]);

	await flush();

	const ranges = consumer.buffered.peek();
	expect(ranges.length).toBe(1);
	expect(ranges[0].start).toEqual(Duration.millis(0));
	expect(ranges[0].end.asMillis()).toBeGreaterThanOrEqual(66);

	track.finish();
	track.close();
	consumer.close();
});

// --- Gap recovery ---

test("Consumer recovers from gap in group sequence numbers", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("data"),
		delay: { max: Duration.millis(100) },
	});

	writeGroupWithLegacyFrames(track, 0n, [0, 20_000]);
	writeGroupWithLegacyFrames(track, 1n, [40_000, 60_000]);
	// Skip group 2
	writeGroupWithLegacyFrames(track, 3n, [120_000, 140_000]);
	writeGroupWithLegacyFrames(track, 4n, [160_000, 180_000]);
	writeGroupWithLegacyFrames(track, 5n, [200_000, 220_000]);
	track.finish();
	track.close();

	await flush();

	const frames = await drainFrames(consumer);
	expect(frames.length >= 4).toBeTruthy();
	consumer.close();
});

// --- Edge cases from design review ---

test("Consumer handles empty decode result without deadlock", async () => {
	let callCount = 0;
	const emptyThenValid: ContainerFormat = {
		decode(_frame: Uint8Array): Frame[] {
			callCount++;
			if (callCount === 1) return []; // empty result
			return [{ payload: new Uint8Array([1]), timestamp: Duration.micros(33_000), keyframe: false }];
		},
	};

	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), { format: emptyThenValid, delay: { max: Duration.millis(500) } });

	const group = hooks.createEmpty(track, 0n);
	group.writeFrame({ payload: new Uint8Array([0x01]), timestamp: Time.Timestamp.fromInstant(now()) }); // empty decode
	group.writeFrame({ payload: new Uint8Array([0x02]), timestamp: Time.Timestamp.fromInstant(now()) }); // valid decode
	group.finish();
	track.finish();
	track.close();

	const frames = await drainFrames(consumer);
	// The empty decode produces no frames, but the second MoQ frame does.
	// Since index 0 was never used (empty result), the first actual frame gets index=1 → keyframe false?
	// Actually index increments per sample, and empty decode means 0 samples → index stays at 0.
	// So the next frame's first sample gets index=0 → keyframe=true.
	expect(frames).toHaveLength(1);
	expect(frames[0].keyframe).toBe(true);
	consumer.close();
});

test("Consumer preserves empty media from formats without endpoint markers", async () => {
	const format: ContainerFormat = {
		decode(): Frame[] {
			return [{ payload: new Uint8Array(), timestamp: Duration.micros(0), keyframe: false }];
		},
	};
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(track.subscribe(), { format, delay: { max: Duration.millis(500) } });
	const group = hooks.createEmpty(track, 0n);
	group.writeFrame({ payload: new Uint8Array([1]), timestamp: Time.Timestamp.fromInstant(now()) });
	group.finish();
	track.finish();
	track.close();

	expect(frameOf(await nextFrame(consumer)).payload).toHaveLength(0);
	consumer.close();
});

// --- CMAF through Consumer ---

test("Consumer with CmafFormat delivers correct timestamps", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: new CmafFormat(TEST_INIT),
		delay: { max: Duration.millis(500) },
	});

	const group = hooks.createEmpty(track, 0n);
	group.writeFrame({
		payload: fragment("key"),
		timestamp: at(0),
	});
	group.writeFrame({
		payload: fragment("delta"),
		timestamp: at(3000),
	});
	group.finish();
	track.finish();
	track.close();

	const frames = await drainFrames(consumer);
	expect(frames).toHaveLength(2);
	expect(frames[0].keyframe).toBe(true); // index 0 override
	expect(frames[1].keyframe).toBe(false); // trusts format
	expect(frames[0].timestamp).toBe(0);
	expect(frames[1].timestamp).toBe(33_333); // 3000/90000 * 1_000_000
	consumer.close();
});

test("Consumer with CmafFormat times an untimed track from tfdt", async () => {
	const track = new Track.Producer("test", {});
	const consumer = new Consumer(replay(track), {
		format: new CmafFormat(TEST_INIT),
		delay: { max: Duration.millis(500) },
	});

	const group = hooks.createEmpty(track, 0n);
	group.writeFrame({ payload: fragment("untimedKey"), timestamp: Time.Timestamp.unscaled(0n) });
	group.writeFrame({ payload: fragment("untimedDelta"), timestamp: Time.Timestamp.unscaled(0n) });
	group.finish();
	track.finish();
	track.close();

	const frames = await drainFrames(consumer);
	expect(frames.map((f) => f.timestamp)).toEqual([1_000_000, 1_033_333]);
	consumer.close();
});

test("CmafFormat decodes the per-sample duration", () => {
	const format = new CmafFormat(TEST_INIT);
	const segment = fragment("key");

	const [frame] = format.decode(segment, at(0));
	// 3000 ticks / 90000 timescale * 1_000_000 = 33333µs
	expect(frame.duration?.asMicros()).toBe(33_333);
});

// --- Duration skipping ---

// Format whose frames carry a fixed 33ms duration; the timestamp is byte 0 (ms).
const durationFormat: ContainerFormat = {
	decode(frame: Uint8Array): Frame[] {
		return [
			{
				payload: frame,
				timestamp: Duration.micros(frame[0] * 1000),
				duration: Duration.micros(33_000),
				keyframe: false,
			},
		];
	},
};

test("a quiet audio successor releases an open group at the playback deadline", async () => {
	const track = new Track.Producer("audio", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("audio"),
		delay: { max: Duration.millis(50) },
	});
	try {
		const first = hooks.createEmpty(track, 0n);
		first.writeFrame({ payload: encodeLegacy(0), timestamp: Time.Timestamp.fromMicros(0) });
		expect((await nextFrame(consumer))?.group).toBe(0n);
		const pending = nextFrame(consumer);
		writeGroupWithLegacyFrames(track, 1n, [40_000]);
		await clock.advance(Duration.millis(49));
		expect(await poll(pending)).toBe("pending");
		await clock.advance(Duration.millis(1));
		expect(await poll(pending)).toMatchObject({ group: 1n });
	} finally {
		consumer.close();
		track.close();
	}
});

test("Consumer duration-skips a stalled group once it is covered", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	// Latency dwarfs the gap, so only duration coverage can trigger the skip.
	const consumer = new Consumer(replay(track), { format: durationFormat, delay: { max: Duration.millis(10_000) } });

	// Group.Producer 0: one frame at ts=0 lasting 33ms, never closed (stalled).
	const g0 = hooks.createEmpty(track, 0n);
	g0.writeFrame({ payload: new Uint8Array([0]), timestamp: Time.Timestamp.fromMicros(0) });

	// Group.Producer 1: closed, starts exactly where group 0's frame ends.
	const g1 = hooks.createEmpty(track, 1n);
	g1.writeFrame({ payload: new Uint8Array([33]), timestamp: Time.Timestamp.fromMicros(33_000) });
	g1.finish();

	track.finish();

	const frames = await drainFrames(consumer);
	expect(frames.map((f) => f.timestamp as number)).toEqual([0, 33_000]);
	expect(frames.map((f) => f.group)).toEqual([0n, 1n]);
	consumer.close();
	track.close();
});

test("Consumer does not duration-skip when the gap is not covered", async () => {
	// Format whose frames last only 10ms, short of the 33ms gap to the next group.
	const shortFormat: ContainerFormat = {
		decode(frame: Uint8Array): Frame[] {
			return [
				{
					payload: frame,
					timestamp: Duration.micros(frame[0] * 1000),
					duration: Duration.micros(10_000),
					keyframe: false,
				},
			];
		},
	};

	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), { format: shortFormat, delay: { max: Duration.millis(10_000) } });

	// Group.Producer 0 stays open and later receives a second frame; nothing covers the gap,
	// so that late frame must survive rather than being skipped.
	const g0 = hooks.createEmpty(track, 0n);
	g0.writeFrame({ payload: new Uint8Array([0]), timestamp: Time.Timestamp.fromMicros(0) });

	const g1 = hooks.createEmpty(track, 1n);
	g1.writeFrame({ payload: new Uint8Array([33]), timestamp: Time.Timestamp.fromMicros(33_000) });
	g1.finish();

	// Let the consumer settle on group 0, then extend it before closing.
	await flush();
	g0.writeFrame({ payload: new Uint8Array([20]), timestamp: Time.Timestamp.fromMicros(20_000) });
	g0.finish();
	track.finish();
	track.close();

	const frames = await drainFrames(consumer);
	expect(frames.map((f) => f.timestamp as number)).toEqual([0, 20_000, 33_000]);
	expect(frames.map((f) => f.group)).toEqual([0n, 0n, 1n]);
	consumer.close();
});

// --- Non-sequential group ids: PTS-timeline-gated incremental delivery (regression) ---

// Group numbers may be non-sequential (large, non-+1 jumps). Delivery follows the PTS *timeline*,
// not the numbering: a next group whose first frame continues where the active group ended must
// surface immediately, even while still open.
test("Consumer delivers a PTS-contiguous next group whose sequence jumped (Legacy)", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: timedLegacy,
		delay: { max: Duration.millis(500) },
	});

	// Group A (seq 1_000_000): one 3000-tick sample, so its content ends at 33_333µs (3000/90000 * 1e6).
	const a = hooks.createEmpty(track, 1_000_000n);
	a.writeFrame({
		payload: encodeLegacyFrame(Math.round((0 / TIMESCALE) * 1_000_000) as number, new Uint8Array([0x01])),
		timestamp: at(0),
	});
	a.finish();

	expect(frameOf(await nextFrame(consumer)).payload).toEqual(new Uint8Array([0x01]));

	const pending = consumer.next();

	// Group B: sequence jumps +90_000, and its first PTS (3045 ticks ~= 33_833µs) sits ~500µs past
	// A.end (33_333µs) -- the sub-millisecond skew a genuinely contiguous CMAF boundary shows because
	// per-sample durations and base-decode-times round to µs independently. It's within the contiguity
	// tolerance, so the timeline is unbroken and B must deliver immediately even while still open.
	const b = hooks.createEmpty(track, 1_090_000n);
	b.writeFrame({
		payload: encodeLegacyFrame(Math.round((3045 / TIMESCALE) * 1_000_000) as number, new Uint8Array([0x02])),
		timestamp: at(3045),
	});

	const result = await poll(pending);
	expect(result).not.toBe("pending");
	expect(frameOf(result).payload).toEqual(new Uint8Array([0x02]));

	consumer.close();
});

// A real PTS gap (the active group's end does NOT reach the next buffered group's first frame) means
// an intermediate group may still be in transit, so we must NOT skip ahead and wreck ordering.
// Delivery resumes only once the missing, timeline-continuous group arrives.
test("Consumer waits on a PTS gap instead of skipping to a later buffered group (Legacy)", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(owed(track, 10_000, 1_000_000n), {
		format: timedLegacy,
		delay: { min: null, max: Duration.millis(10_000) },
	});

	// Group A (seq 1_000_000): content ends at 33_333µs.
	const a = hooks.createEmpty(track, 1_000_000n);
	a.writeFrame({
		payload: encodeLegacyFrame(Math.round((0 / TIMESCALE) * 1_000_000) as number, new Uint8Array([0x01])),
		timestamp: at(0),
	});
	a.finish();

	expect(frameOf(await nextFrame(consumer)).payload).toEqual(new Uint8Array([0x01]));

	const pending = consumer.next();

	// Group C (seq 1_090_000) starts at 90_000 ticks (1_000_000µs) -- far past A.end (33_333µs), a real
	// gap. An intermediate group may still be in transit, so C must NOT be delivered yet. Appending
	// B and C declared the starts between the groups skipped, so B's alone is owed.
	hooks.skipTrackGroups(track, 1_000_001n, 1_045_000n);
	hooks.skipTrackGroups(track, 1_045_001n, 1_090_000n);
	const c = hooks.createEmpty(track, 1_090_000n);
	c.writeFrame({
		payload: encodeLegacyFrame(Math.round((90_000 / TIMESCALE) * 1_000_000) as number, new Uint8Array([0x03])),
		timestamp: at(90_000),
	});

	// Held until the max delay runs out: the gap is not eagerly skipped.
	await clock.advance(Duration.millis(9_999));
	expect(await poll(pending)).toBe("pending");

	// The missing group B arrives, contiguous with A (first PTS 3000 ticks = 33_333µs = A.end); it
	// continues the timeline, so delivery resumes with B's frame.
	const b = hooks.createEmpty(track, 1_045_000n);
	b.writeFrame({
		payload: encodeLegacyFrame(Math.round((3000 / TIMESCALE) * 1_000_000) as number, new Uint8Array([0x02])),
		timestamp: at(3000),
	});

	const result = await pending;
	expect(frameOf(result).payload).toEqual(new Uint8Array([0x02]));

	consumer.close();
});

// A group can finish before it becomes the active one (it arrived and completed while an earlier
// group was still open). The cursor then moves past it in next() rather than in #runGroup, so that
// is where its presentation end has to be recorded. Miss it and the stale end from the group before
// blocks every later contiguous group.
test("Consumer delivers a contiguous group after one that completed out of order (Legacy)", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: timedLegacy,
		delay: { max: Duration.millis(10_000) },
	});

	// A (seq 1_000_000) stays open so it remains the active group.
	const a = hooks.createEmpty(track, 1_000_000n);
	a.writeFrame(timedFrame(0x01, 0, 0));

	expect(frameOf(await nextFrame(consumer)).payload).toEqual(new Uint8Array([0x01]));

	// A's second frame stays buffered so A can't be duration-skipped. A ends at 6000 ticks (66_666µs).
	a.writeFrame(timedFrame(0x02, 3000, 1));
	await flush();

	// B (seq 1_045_000) starts at A's end and is CLOSED while A is still active, so B's own finally
	// block sees sequence !== #active and never records anything. B ends at 9000 ticks (100_000µs).
	const b = hooks.createEmpty(track, 1_045_000n);
	b.writeFrame(timedFrame(0x03, 6000, 2));
	b.finish();
	await flush();

	a.finish();
	expect(frameOf(await consumer.next()).payload).toEqual(new Uint8Array([0x02]));
	expect(frameOf(await consumer.next()).payload).toEqual(new Uint8Array([0x03]));

	// C (seq 1_090_000) starts at B's end, so it continues the timeline and must deliver.
	const pending = consumer.next();
	const c = hooks.createEmpty(track, 1_090_000n);
	c.writeFrame(timedFrame(0x04, 9000, 3));

	const result = await poll(pending);
	expect(result).not.toBe("pending");
	expect(frameOf(result).payload).toEqual(new Uint8Array([0x04]));

	consumer.close();
});

// A resubscribe can replay a stale group, lose the group after it, then carry on live. Once the head
// past the hole starts a whole budget behind the newest content, whatever is missing would arrive too
// old to play, so the head is the group to play next and must not be dropped as "slow".
test("Consumer plays the head once a waited-out gap exceeds the budget (Legacy)", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(owed(track, 100, 1000n), {
		format: timedLegacy,
		delay: { min: null, max: Duration.millis(100) },
	});

	// A (seq 1000): one frame, ends at 3000 ticks (33_333µs).
	const a = hooks.createEmpty(track, 1000n);
	a.writeFrame(timedFrame(0x01, 0, 0));
	expect(frameOf(await nextFrame(consumer)).payload).toEqual(new Uint8Array([0x01]));
	a.finish();

	// The reader is parked on the missing 1001, as a decoder is while it waits for the next group.
	const pending = consumer.next();

	// B (seq 2000) starts at 90_000 ticks (1_000_000µs), a second past A's end. The missing groups end
	// where B starts, so B alone proves nothing: one may hold media just before it.
	const b = hooks.createEmpty(track, 2000n);
	b.writeFrame(timedFrame(0x02, 90_000, 1));
	expect(await poll(pending)).toBe("pending");

	// C (seq 2001) carries on live 200ms past B's start, so anything missing below B is too old to play.
	const c = hooks.createEmpty(track, 2001n);
	c.writeFrame(timedFrame(0x03, 108_000, 2));

	// The missing group's span was never delivered, so a gap from A's end to B comes first.
	const result = await poll(pending);
	expect(result).toEqual({ kind: "gap", timestamp: Duration.micros(33_333), duration: Duration.micros(966_667) });
	expect(frameOf(await consumer.next()).payload).toEqual(new Uint8Array([0x02]));

	consumer.close();
});

// A gap still inside the budget is waited out: the missing group may yet arrive in time.
test("Consumer waits on a gap within the budget, then plays the head once it exceeds it (Legacy)", async () => {
	const track = hooks.pendingTrack("test");
	const consumer = new Consumer(owed(track, 100, 1000n), {
		format: timedLegacy,
		delay: { min: null, max: Duration.millis(100) },
	});

	// A (seq 1000): one frame, ends at 3000 ticks (33_333µs).
	const a = hooks.createEmpty(track, 1000n);
	a.writeFrame(timedFrame(0x01, 0, 0));
	expect(frameOf(await nextFrame(consumer)).payload).toEqual(new Uint8Array([0x01]));
	a.finish();

	// B (seq 2000) starts at 6000 ticks (66_667µs): a gap, but only 33ms past A's end.
	const b = hooks.createEmpty(track, 2000n);
	b.writeFrame(timedFrame(0x02, 6000, 1));

	// Waited out until just short of the budget.
	const pending = consumer.next();
	await clock.advance(Duration.millis(99));
	expect(await poll(pending)).toBe("pending");

	// B alone grows past the budget (up to 12_000 ticks, 100ms past A's end and beyond). The ordered
	// read measures the hole against the newest group's start, so that proves nothing yet.
	for (let i = 1; i <= 3; i++) {
		b.writeFrame(timedFrame(0x02, 6000 + i * 3000, 1 + i));
		await flush();
	}
	expect(await poll(pending)).toBe("pending");

	// B landed a whole budget ago, so the wall clock gives the hole up.
	await clock.advance(Duration.millis(1));
	const result = await poll(pending);
	expect(result).toEqual({ kind: "gap", timestamp: Duration.micros(33_333), duration: Duration.micros(33_334) });
	expect(frameOf(await consumer.next()).payload).toEqual(new Uint8Array([0x02]));

	consumer.close();
});

// --- Gaps and ends ---

// A gap is what downstream buffer accounting keys on, so it must appear exactly when the consumer
// dropped something. Group numbers can't answer that: they aren't required to be sequential, and
// adjacency doesn't rule out a group the max delay check dropped on the way past.
test("Consumer yields no gap while nothing is dropped", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("data"),
		delay: { max: Duration.millis(100) },
	});

	writeGroupWithLegacyFrames(track, 0n, [0, 33_000]);
	await flush();

	expect(frameOf(await consumer.next()).timestamp.asMicros()).toBe(0);
	expect(frameOf(await consumer.next()).timestamp.asMicros()).toBe(33_000);

	writeGroupWithLegacyFrames(track, 1n, [66_000]);
	await flush();
	expect(frameOf(await consumer.next()).timestamp.asMicros()).toBe(66_000); // group 1 continues group 0

	consumer.close();
});

test("Consumer reads a marker group as an end, not a gap", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("audio"),
		delay: { max: Duration.millis(2_000) },
	});

	writeGroupWithLegacyFrames(track, 0n, [0]);
	// One microsecond in, since a group's first frame has to start after the one before.
	writeMarkerGroup(track, 1n, 1);
	writeGroupWithLegacyFrames(track, 2n, [1_000_000]);
	await flush();

	expect(frameOf(await consumer.next()).timestamp.asMicros()).toBe(0);
	expect(await consumer.next()).toEqual({ kind: "end", group: 1n, end: Duration.micros(1) });
	// A declared stop loses nothing, so no gap follows it.
	expect(frameOf(await consumer.next()).timestamp.asMicros()).toBe(1_000_000);

	consumer.close();
});

test("Consumer empty groups mean nothing", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("audio"),
		delay: { max: Duration.millis(2_000) },
	});

	writeGroupWithLegacyFrames(track, 0n, [0]);
	const empty = hooks.createEmpty(track, 1n);
	empty.finish();
	writeGroupWithLegacyFrames(track, 2n, [1_000]);
	await flush();

	expect(frameOf(await consumer.next()).timestamp.asMicros()).toBe(0);
	expect(frameOf(await consumer.next()).timestamp.asMicros()).toBe(1_000);

	consumer.close();
});

test("Consumer reads a latency skip as one gap", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("audio"),
		delay: { max: Duration.millis(0) },
	});

	writeGroupWithLegacyFrames(track, 0n, [0]);
	await flush();
	expect((await nextFrame(consumer))?.frame?.timestamp.asMicros()).toBe(0);

	writeGroupWithLegacyFrames(track, 2n, [100_000]);
	await flush();

	expect(await consumer.next()).toEqual({
		kind: "gap",
		timestamp: Duration.micros(0),
		duration: Duration.micros(100_000),
	});
	expect(frameOf(await consumer.next()).timestamp.asMicros()).toBe(100_000);

	consumer.close();
});

test("Consumer reads a timestamp hole as a gap", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("audio"),
		delay: { max: Duration.millis(0) },
	});

	writeGroupWithLegacyFrames(track, 0n, [0]);
	await flush();
	expect((await nextFrame(consumer))?.frame?.timestamp.asMicros()).toBe(0);

	writeGroupWithLegacyFrames(track, 3n, [1_000_000]);
	await flush();

	expect(await consumer.next()).toEqual({
		kind: "gap",
		timestamp: Duration.ZERO,
		duration: Duration.micros(1_000_000),
	});
	expect(frameOf(await consumer.next()).timestamp.asMicros()).toBe(1_000_000);

	consumer.close();
});

test("Consumer reads a shed marker group as a gap", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: new LegacyFormat("audio"),
		delay: { max: Duration.millis(0) },
	});

	const group0 = hooks.createEmpty(track, 0n);
	group0.writeFrame({
		payload: encodeLegacy(0),
		timestamp: Time.Timestamp.fromMicros(0),
	});
	await flush();
	expect((await nextFrame(consumer))?.frame?.timestamp.asMicros()).toBe(0);

	writeMarkerGroup(track, 1n, 1);
	writeGroupWithLegacyFrames(track, 2n, [500]);
	await flush();

	// The zero budget sheds the marker unread, and what it declared is lost with it.
	expect(await consumer.next()).toEqual({
		kind: "gap",
		timestamp: Duration.micros(0),
		duration: Duration.micros(500),
	});
	expect(frameOf(await consumer.next()).timestamp.asMicros()).toBe(500);
	group0.finish();

	consumer.close();
});

// The case the group-number heuristic got backwards: ids jump, but the PTS timeline is unbroken.
test("Consumer yields no gap across a PTS-contiguous group id jump (Legacy)", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(replay(track), {
		format: timedLegacy,
		delay: { max: Duration.millis(10_000) },
	});

	const a = hooks.createEmpty(track, 1_000_000n);
	a.writeFrame(timedFrame(0x01, 0, 0));
	a.finish();

	expect(frameOf(await nextFrame(consumer)).payload).toEqual(new Uint8Array([0x01]));

	// Sequence jumps +90_000 but the first PTS meets A's end, so nothing is missing.
	const b = hooks.createEmpty(track, 1_090_000n);
	b.writeFrame(timedFrame(0x02, 3000, 1));

	expect(frameOf(await consumer.next()).payload).toEqual(new Uint8Array([0x02]));

	consumer.close();
});

test("a complete group times its final video picture in track ticks", async () => {
	const track = new Track.Producer("video", { timescale: Time.Timescale.MILLI, maxAge: null });
	const producer = new LegacyProducer(track, new LegacyFormat("video"));
	producer.encode(new Uint8Array([1]), Duration.millis(100), true);
	producer.encode(new Uint8Array([2]), Duration.millis(125), false);
	producer.cut(Duration.millis(160));
	producer.finish();

	const consumer = new Consumer(replay(track), { format: new LegacyFormat("video") });
	try {
		expect(frameOf(await consumer.next()).duration).toBeUndefined();
		expect(frameOf(await consumer.next()).duration?.asMicros()).toBe(35_000);
		expect(await consumer.next()).toBeUndefined();
	} finally {
		consumer.close();
	}
});

test("a nanosecond group end can exceed the safe integer range in track ticks", async () => {
	const track = new Track.Producer("video", { timescale: Time.Timescale.NANO, maxAge: null });
	const group = track.appendGroup({
		timestamp: Time.Timestamp.fromNanos(0),
		payload: encodeLegacyFrame(0, new Uint8Array([1])),
	});
	group.finishAt(9_007_199_254_741_000n);
	track.finish();
	const consumer = new Consumer(replay(track), { format: new LegacyFormat("video") });
	try {
		expect(frameOf(await consumer.next()).duration?.asMicros()).toBe(9_007_199_254_741);
		expect(await consumer.next()).toBeUndefined();
	} finally {
		consumer.close();
		track.close();
	}
});

test("a CTS decode end does not time a presentation", async () => {
	const track = new Track.Producer("video", { timescale: Time.Timescale.MILLI, maxAge: null });
	const group = track.appendGroup({ timestamp: Time.Timestamp.fromMillis(100), payload: new Uint8Array([40, 1]) });
	group.finishAt(160n);
	track.finish();
	const consumer = new Consumer(replay(track), { format: new CtsFormat("video") });
	try {
		const frame = frameOf(await consumer.next());
		expect(frame.timestamp.asMillis()).toBe(140);
		expect(frame.duration).toBeUndefined();
	} finally {
		consumer.close();
		track.close();
	}
});

test("an age skip sees the live video's late end before judging a gap", async () => {
	const track = micro("test");
	const consumer = new Consumer(replay(track), { format: new LegacyFormat("video") });
	const picture = (ms: number) => ({
		timestamp: Time.Timestamp.fromMillis(ms),
		payload: encodeLegacyFrame(ms * 1000, new Uint8Array([1])),
	});
	try {
		const first = hooks.createEmpty(track, 0n);
		first.writeFrame(picture(0));
		first.writeFrame(picture(100));
		expect(frameOf(await consumer.next()).timestamp.asMillis()).toBe(0);
		expect(frameOf(await consumer.next()).timestamp.asMillis()).toBe(100);
		first.finishAt(200_000n);
		const next = hooks.createEmpty(track, 200_000n);
		next.writeFrame(picture(200));
		await flush();
		expect(frameOf(await consumer.next()).timestamp.asMillis()).toBe(200);
	} finally {
		consumer.close();
		track.close();
	}
});

test("a live video frame is delivered before its group end arrives", async () => {
	const track = micro("test");
	const consumer = new Consumer(track.subscribe(), {
		format: new LegacyFormat("video"),
		delay: { max: Duration.millis(500) },
	});
	const group = hooks.appendEmpty(track, Time.Timestamp.fromMicros(0));
	group.writeFrame({
		payload: encodeLegacyFrame(0, new Uint8Array([1])),
		timestamp: Time.Timestamp.fromMicros(0),
	});
	let delivered = false;
	const read = consumer.next().then((value) => {
		delivered = true;
		return value;
	});
	await flush();
	expect(delivered).toBe(true);
	expect(frameOf(await read).timestamp.asMicros()).toBe(0);
	group.finishAt(15_000n);
	track.finish();
	track.close();
	// A late group end advances the timeline without declaring a pause.
	expect(await consumer.next()).toBeUndefined();
	consumer.close();
	track.finish();
	track.close();
});

test("audio discontinuity writes no duration marker", async () => {
	const track = micro("test");
	const subscriber = track.subscribe();
	const producer = new LegacyProducer(track, new LegacyFormat("audio"));
	producer.encode(new Uint8Array([1]), Duration.micros(0), true);
	producer.discontinuity(Duration.micros(15_000));
	const group = await subscriber.recvGroup();
	expect(await group?.readFrame()).toBeDefined();
	expect(await group?.readFrame()).toBeUndefined();
	producer.finish();
});

for (const code of [StreamCode.Cancel, StreamCode.Internal, StreamCode.Old, StreamCode.Evicted, StreamCode.app(1170)]) {
	test(`Consumer preserves frames and continues after group reset ${code}`, async () => {
		const track = micro("test");
		const consumer = new Consumer(replay(track), {
			format: new LegacyFormat("data"),
			delay: { max: Duration.millis(0) },
		});
		const error = spyOn(console, "error").mockImplementation(() => {});
		try {
			const group = hooks.appendEmpty(track, Time.Timestamp.fromMicros(0));
			group.writeFrame({
				payload: encodeLegacyFrame(0, new Uint8Array([1])),
				timestamp: Time.Timestamp.fromMicros(0),
			});
			await flush();
			hooks.abortGroup(group, new NetError.Stream(code));
			await flush();
			expect(frameOf(await nextFrame(consumer)).payload).toEqual(new Uint8Array([1]));
			// A reader left waiting learns whether what it lost aged out.
			expect(consumer.evicted.peek()).toBe(false);
			const resumes = consumer.next();
			await flush();
			expect(consumer.evicted.peek()).toBe(code === StreamCode.Old || code === StreamCode.Evicted);
			const next = hooks.appendEmpty(track, Time.Timestamp.fromMicros(1));
			next.writeFrame({
				payload: encodeLegacyFrame(1, new Uint8Array([2])),
				timestamp: Time.Timestamp.fromMicros(1),
			});
			next.finish();
			// The reset cut the group's tail.
			expect(await resumes).toEqual({
				kind: "gap",
				timestamp: Duration.ZERO,
				duration: Duration.micros(1),
			});
			expect(consumer.evicted.peek()).toBe(false);
			const resumed = frameOf(await consumer.next());
			expect(resumed.payload).toEqual(new Uint8Array([2]));
			expect(resumed.keyframe).toBe(true);
			expect(error).not.toHaveBeenCalled();
		} finally {
			consumer.close();
			track.finish();
			track.close();
			error.mockRestore();
		}
	});
}

for (const end of [
	null,
	new NetError.Stream(StreamCode.Cancel),
	new NetError.Stream(StreamCode.Internal),
	new NetError.Session(SessionCode.ProtocolViolation),
]) {
	test(`Consumer settles a pending read when the track ends: ${end}`, async () => {
		const track = new Track.Producer("test", {});
		const consumer = new Consumer(replay(track), { format: new LegacyFormat("data") });
		try {
			const pending = consumer.next();
			if (end) hooks.abortTrack(track, end);
			else {
				track.finish();
				track.close();
			}
			if (end) await expect(pending).rejects.toBe(end);
			else expect(await pending).toBeUndefined();
		} finally {
			consumer.close();
		}
	});
}

test("a group reset does not hide a later container decode failure", async () => {
	const track = micro("test");
	const consumer = new Consumer(replay(track), { format: new LegacyFormat("data") });
	try {
		const reset = hooks.appendEmpty(track, Time.Timestamp.fromMicros(0));
		await flush();
		hooks.abortGroup(reset, new NetError.Stream(StreamCode.Cancel));
		await flush();
		const malformed = hooks.appendEmpty(track, Time.Timestamp.fromMicros(1));
		// A truncated timestamp varint.
		malformed.writeFrame({ payload: new Uint8Array([0x80]), timestamp: Time.Timestamp.fromMicros(1) });
		malformed.finish();
		track.finish();
		track.close();
		await expect(nextFrame(consumer)).rejects.toThrow("buffer too short");
	} finally {
		consumer.close();
		track.finish();
		track.close();
	}
});

for (const end of [
	null,
	new NetError.Stream(StreamCode.Internal),
	new NetError.Session(SessionCode.ProtocolViolation),
]) {
	test(`Consumer drains a permanent buffered gap after track termination: ${end}`, async () => {
		const track = hooks.pendingTrack("test");
		const consumer = new Consumer(replay(track), {
			format: new LegacyFormat("data"),
			delay: { max: Duration.millis(10_000) },
		});
		try {
			writeGroupWithLegacyFrames(track, 0n, [0]);
			expect(await nextFrame(consumer)).toMatchObject({ group: 0n });
			writeGroupWithLegacyFrames(track, 2n, [1_000_000]);
			await flush();
			const pending = consumer.next();
			if (end) hooks.abortTrack(track, end);
			else {
				track.finish();
				track.close();
			}
			const resumed = await poll(pending);
			expect(resumed).not.toBe("pending");
			if (resumed === "pending") return;
			expect(resumed).toEqual({
				kind: "gap",
				timestamp: Duration.micros(0),
				duration: Duration.micros(1_000_000),
			});
			expect(await consumer.next()).toMatchObject({
				kind: "frame",
				group: 2n,
				frame: { timestamp: Duration.micros(1_000_000) },
			});
			if (end) await expect(consumer.next()).rejects.toBe(end);
			else expect(await consumer.next()).toBeUndefined();
		} finally {
			consumer.close();
			track.finish();
			track.close();
		}
	});
}

test("LegacyFormat rejects a timestamp past 2^53 - 1 instead of rounding", () => {
	const frame = Varint.encode(2n ** 53n + 1n);
	expect(() => new LegacyFormat("video").decode(frame)).toThrow(/larger than 53-bits/);
});

// Mirrors the Rust `container::Finished` doctest: the track `finish` returns takes no frame, at
// compile time and at run time.
test("finishing a Legacy Producer returns a track that takes no frame", () => {
	const producer = new LegacyProducer(micro("test"), new LegacyFormat("video"));
	producer.encode(new Uint8Array([1]), Duration.micros(0), true);
	const finished = producer.finish();
	// @ts-expect-error a finished track takes no frame
	expect(() => finished.encode(new Uint8Array([1]), Duration.micros(33_000), true)).toThrow();
});

// Why a reader goes without groups: a live join on 20 ms groups with a 50 ms max delay, 900 ms behind
// the newest and waiting on the first frame of the group before it. Each loses a run its own way.
const losses = {
	// Held whole, and dropped here to catch up.
	shed: (track: Track.Producer) => {
		for (let ms = 500; ms < 800; ms += 20) {
			const timestamp = Time.Timestamp.fromMillis(ms);
			const payload = encodeLegacyFrame(ms * 1000, new Uint8Array([1]));
			track.appendGroup({ payload, timestamp }).finishAt(BigInt((ms + 20) * 1000));
		}
	},
	expired: (track: Track.Producer) => hooks.dropTrackGroups(track, 100_000n, 200_000n, { reason: "old" }),
	missing: (track: Track.Producer) => hooks.dropTrackGroups(track, 300_000n, 400_000n, { reason: "drop" }),
};
for (const causes of [["shed"], ["expired"], ["missing"], ["expired", "missing", "shed"]] as const) {
	test(`Consumer reports ${causes.join("+")} groups in one warning`, async () => {
		const track = micro("test");
		const max = Duration.millis(50);
		const consumer = new Consumer(track.subscribe({ ranges: [{ start: { live: { min: null, max } } }] }), {
			format: new LegacyFormat("audio"),
			delay: { max },
		});
		const warn = spyOn(console, "warn").mockImplementation(() => {});
		try {
			writeGroupWithLegacyFrames(track, 0n, [0]);
			expect(await nextFrame(consumer)).toMatchObject({ group: 0n });
			const resumes = consumer.next();
			for (const cause of ["expired", "missing", "shed"] as const) {
				if ((causes as readonly string[]).includes(cause)) losses[cause](track);
			}
			const head = hooks.createEmpty(track, 860_000n);
			writeGroupWithLegacyFrames(track, 900_000n, [900_000]);
			await flush();
			expect(warn).not.toHaveBeenCalled();
			// Only what upstream expired reads as evicted while the reader waits.
			expect(consumer.evicted.peek()).toBe((causes as readonly string[]).includes("expired"));

			for (const ms of [860, 870, 880]) {
				head.writeFrame({
					payload: encodeLegacyFrame(ms * 1000, new Uint8Array([2])),
					timestamp: Time.Timestamp.fromMillis(ms),
				});
			}
			head.finish();
			expect(await resumes).toMatchObject({ kind: "gap", duration: Duration.millis(860) });
			for (const ms of [860, 870, 880]) {
				expect(frameOf(await consumer.next()).timestamp.asMillis()).toBe(ms);
			}
			expect(consumer.evicted.peek()).toBe(false);
			expect(warn.mock.calls).toEqual([
				[`skipping ${causes.join("+")} groups: track=test 1 -> 860000 behind=900ms`],
			]);
		} finally {
			consumer.close();
			track.finish();
			track.close();
			warn.mockRestore();
		}
	});
}

// The transport reports a group cut in its cache as a gap itself, so this one fails once handed over.
for (const [code, cause] of [
	[StreamCode.Evicted, "expired"],
	[StreamCode.Cancel, "missing"],
] as const) {
	test(`Consumer reports a late group upstream reset with ${code} as ${cause}, not shed`, async () => {
		const track = micro("test");
		const max = Duration.millis(50);
		const ordered = track.subscribe({ ranges: [{ start: { live: { min: null, max } } }] }).ordered();
		const consumer = new Consumer(track.subscribe(), {
			format: new LegacyFormat("audio"),
			delay: { max },
			ordered,
		});
		const warn = spyOn(console, "warn").mockImplementation(() => {});
		try {
			writeGroupWithLegacyFrames(track, 0n, [0]);
			expect(await nextFrame(consumer)).toMatchObject({ group: 0n });
			const resumes = consumer.next();
			const cut = hooks.createEmpty(track, 100_000n);
			// Two frames, so one is still unread when the group is judged by its first.
			for (const ms of [100, 110]) {
				cut.writeFrame({
					payload: encodeLegacyFrame(ms * 1000, new Uint8Array([1])),
					timestamp: Time.Timestamp.fromMillis(ms),
				});
			}
			writeGroupWithLegacyFrames(track, 200_000n, [200_000]);
			writeGroupWithLegacyFrames(track, 300_000n, [300_000]);
			const take = ordered.tryNextItem.bind(ordered);
			spyOn(ordered, "tryNextItem").mockImplementation(() => {
				const item = take();
				if (item?.group?.start === 300_000n) hooks.abortGroup(cut, new NetError.Stream(code));
				return item;
			});
			await flush();
			expect(await resumes).toMatchObject({ kind: "gap" });
			expect(warn.mock.calls).toEqual([[`skipping ${cause} groups: track=test 1 -> 200000 behind=300ms`]]);
		} finally {
			consumer.close();
			track.finish();
			track.close();
			warn.mockRestore();
		}
	});
}

test("Consumer reports the publisher's edge across an empty head", async () => {
	const track = micro("lag");
	const consumer = new Consumer(replay(track), { format: new LegacyFormat("audio"), delay: { max: null } });
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	try {
		writeGroupWithLegacyFrames(track, 0n, [0]);
		expect(await consumer.next()).toMatchObject({ group: 0n });
		losses.missing(track);
		hooks.createEmpty(track, 400_000n).finish();
		writeGroupWithLegacyFrames(track, 500_000n, [500_000]);
		hooks.reportedLargest(track, { group: 900_000n, frame: 0 }, false);
		await flush();
		expect(await consumer.next()).toMatchObject({ kind: "gap", duration: Duration.millis(500) });
		expect(warn.mock.calls).toEqual([["skipping missing groups: track=lag 1 -> 500000 behind=900ms"]]);
	} finally {
		consumer.close();
		track.close();
		warn.mockRestore();
	}
});

test.each(["direct", "routed"] as const)(
	"Consumer does constant work per packet behind 500 finished audio groups (%s)",
	async (source) => {
		const { track, sub, close } = playback(source);
		const ordered = sub.ordered();
		sub.ordered = () => ordered;
		let probes = 0;
		const next = ordered.nextItem.bind(ordered);
		ordered.nextItem = async () => {
			const item = await next();
			if (item?.group) {
				const read = item.group.tryReadFrame.bind(item.group);
				item.group.tryReadFrame = () => {
					probes++;
					return read();
				};
			}
			return item;
		};
		const skipped = ordered.isSkipped.bind(ordered);
		ordered.isSkipped = (from, to) => {
			probes++;
			return skipped(from, to);
		};
		// Count timestamps as well as transport probes. A span scan does no I/O.
		const format = new LegacyFormat("audio");
		const decode = format.decode.bind(format);
		let stamps = 0;
		format.decode = (payload) => {
			const frames = decode(payload);
			const stamp = frames[0].timestamp;
			const micros = stamp.asMicros.bind(stamp);
			stamp.asMicros = () => {
				stamps++;
				return micros();
			};
			return frames;
		};
		const consumer = new Consumer(sub, { format, delay: { max: Duration.secs(10) } });
		try {
			for (let i = 0; i < 500; i++) {
				track
					.appendGroup({ timestamp: Time.Timestamp.fromMillis(i * 20), payload: encodeLegacy(i * 20_000) })
					.finish();
			}
			await flush();
			expect(consumer.buffered.peek().map(({ start, end }) => [start.asMillis(), end.asMillis()])).toEqual([
				[0, 9980],
			]);
			for (let i = 0; i < 500; i++) expect(frameOf(await consumer.next()).timestamp.asMillis()).toBe(i * 20);
			// Per group: one frame, one EOF, one join to the previous range, one cursor step.
			expect(probes).toBeLessThanOrEqual(4 * 500);
			// One decode and age check, both ends of the appended range, two range
			// updates on drain, then the read and the emitted timestamp.
			expect(stamps).toBeLessThanOrEqual(8 * 500);
		} finally {
			consumer.close();
			close();
		}
	},
);

test.each(["direct", "routed", "retained"] as const)(
	"Consumer splits a buffered range when its skip declaration is forgotten (%s)",
	async (source) => {
		const { track, sub, close } = playback(source === "retained" ? "routed" : source);
		const local = replay(track);
		const drops = hooks.skipSource(local);
		local.close();
		if (!(drops instanceof DropSet)) throw new Error("expected a local drop set");
		const consumer = new Consumer(sub, { format: new LegacyFormat("audio"), delay: { max: null } });
		const append = (ms: number) => {
			track.appendGroup({ timestamp: Time.Timestamp.fromMillis(ms), payload: encodeLegacy(ms * 1000) }).finish();
		};
		try {
			append(0);
			append(20);
			await flush();
			expect(consumer.buffered.peek()).toEqual([{ start: Duration.ZERO, end: Duration.millis(20) }]);
			// The cache retired the proof between these groups. Neither frame had a known duration.
			drops.set(1n, 20_000n);
			if (source === "retained") {
				const route = hooks.skipSource(sub);
				if (!("skips" in route && route.skips instanceof Skips)) throw new Error("expected a logical track");
				route.skips.learn([{ start: 1n, end: 20_000n }]);
				append(30);
				await flush();
				expect(consumer.buffered.peek()).toEqual([{ start: Duration.ZERO, end: Duration.millis(30) }]);
				// Only the route still knows this skip. Expire its retained runs.
				await clock.advance(Duration.secs(38));
				route.skips.since(0, true, 0n, 20_000n);
			}
			append(40);
			await flush();
			expect(consumer.buffered.peek()).toEqual([
				{ start: Duration.ZERO, end: Duration.ZERO },
				{ start: Duration.millis(20), end: Duration.millis(40) },
			]);
		} finally {
			consumer.close();
			close();
		}
	},
);
