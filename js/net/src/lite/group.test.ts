import { afterEach, beforeEach, expect, test } from "bun:test";
import type { Installed } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { FrameTooLarge, ProtocolViolation, StreamCode, StreamError } from "../error.ts";
import { Encoder } from "../flate/encoder.ts";
import { Producer } from "../group.ts";
import { MAX_FRAME_BYTES } from "../index.ts";
import { hooks } from "../internal.ts";
import { concat, encodeVarint, Reader, Writer } from "../stream.ts";
import { Timestamp } from "../time.ts";
import { RESERVED } from "../util/key.ts";
import * as Varint from "../varint.ts";
import { frameDecoder, Group, readFrames, type WireFrame } from "./group.ts";
import { frameHeader } from "./publisher.ts";
import { hasLengthFirst, Version } from "./version.ts";

let installed: Installed;
beforeEach(() => {
	installed = new Manual().install();
});
afterEach(() => {
	installed.close();
});

const SCALE = 1000;

// The frames below are QUIC varints, so the streams read them as lite-06.
const VERSION = Version.DRAFT_06;

/** Frames as a group stream carries them: a zigzag timestamp delta when timestamped, then the sized payload. */
function encode(frames: { delta?: number; payload: number[] }[]): Uint8Array {
	const bytes: number[] = [];
	for (const { delta, payload } of frames) {
		if (delta !== undefined) bytes.push(...Varint.encode(delta < 0 ? -2 * delta - 1 : 2 * delta));
		bytes.push(...Varint.encode(payload.length), ...payload);
	}
	return new Uint8Array(bytes);
}

function streamOf(chunks: Uint8Array[], version: Version = VERSION): Reader {
	return new Reader(
		new ReadableStream<Uint8Array>({
			start(controller) {
				for (const chunk of chunks) controller.enqueue(chunk);
				controller.close();
			},
		}),
		undefined,
		version,
	);
}

test("every frame in a chunk reaches the reader before it wakes", async () => {
	const producer = new Producer(0n);
	const consumer = producer.consume();
	const frames = Array.from({ length: 10 }, (_, index) => ({ delta: 1, payload: [index] }));
	const done = readFrames(streamOf([encode(frames)]), producer, { scale: SCALE });

	expect((await consumer.readFrame())?.payload).toEqual(new Uint8Array([0]));
	expect(consumer.frameCount).toBe(10);
	await done;
});

test("frames split at every byte keep their payloads and drop their timestamps", async () => {
	const producer = new Producer(0n);
	const consumer = producer.consume();
	// Deltas wide enough for multi-byte varints, and one that steps back, as a lite-05/06
	// publisher's B-frames may: the receiver drops them all.
	const frames = [
		{ delta: 100, payload: [1] },
		{ delta: 20_000, payload: [2, 2] },
		{ delta: -50, payload: [] },
		{ delta: 0, payload: Array.from({ length: 300 }, () => 4) },
	];
	const bytes = encode(frames);
	const chunks = Array.from(bytes, (byte) => new Uint8Array([byte]));

	await readFrames(streamOf(chunks), producer, { scale: SCALE });
	producer.finish();

	for (const { payload } of frames) {
		const frame = await consumer.readFrame();
		expect(frame?.payload).toEqual(new Uint8Array(payload));
		// A bare timestamp: the group's key.
		expect(frame?.timestamp).toEqual(Timestamp.unscaled(0));
	}
	expect(await consumer.readFrame()).toBeUndefined();
});

test("frames without a timescale carry no timestamp prefix", async () => {
	const producer = new Producer(0n);
	const consumer = producer.consume();
	await readFrames(streamOf([encode([{ payload: [7] }, { payload: [8, 9] }])]), producer, { scale: 0 });
	producer.finish();

	expect((await consumer.readFrame())?.payload).toEqual(new Uint8Array([7]));
	expect((await consumer.readFrame())?.payload).toEqual(new Uint8Array([8, 9]));
	expect(await consumer.readFrame()).toBeUndefined();
});

test("a stream that ends inside a frame rejects", async () => {
	const producer = new Producer(0n);
	const bytes = encode([{ delta: 1, payload: [1, 2, 3] }]);
	await expect(
		readFrames(streamOf([bytes.subarray(0, bytes.byteLength - 1)]), producer, { scale: SCALE }),
	).rejects.toThrow("unexpected end of stream");
});

test("stops once the group closes", async () => {
	const producer = new Producer(0n);
	// Never ends: only the close can stop the read.
	const stream = new Reader(new ReadableStream<Uint8Array>(), undefined, VERSION);
	const done = readFrames(stream, producer, { scale: SCALE });
	producer.finish();
	await done;
});

// Lite-07 FRAME leads with its Payload Length, the payload size plus one, then the timestamp delta
// and inflated size; an earlier one ends its header with the size. Each version decodes what the
// publisher encodes, timestamps and inflated sizes included.
test.each([Version.DRAFT_06, Version.DRAFT_07])("a FRAME round-trips on %s", async (version) => {
	const lengthFirst = hasLengthFirst(version);
	expect(lengthFirst).toBe(version === Version.DRAFT_07);
	// Lite-07's frame 0 sits at its group's start, so it carries no delta.
	const frames = [
		{ delta: lengthFirst ? 0n : 100n, payload: [1] },
		{ delta: 20_000n, payload: [2, 2] },
		{ delta: lengthFirst ? 50n : -50n, payload: [] },
	];
	const encoded = frames.map(({ delta, payload }, index) =>
		concat([
			frameHeader(version, delta, undefined, payload.length, lengthFirst, index === 0),
			new Uint8Array(payload),
		]),
	);
	// The first field is the size plus one on lite-07, and the timestamp delta before it.
	const first = encoded[0];
	if (lengthFirst) expect(Array.from(first.subarray(0, 1))).toEqual(Array.from(encodeVarint(2, version)));
	else expect(Array.from(first.subarray(first.length - 2))).toEqual([1, 1]);

	const producer = new Producer(0n);
	// Only lite-05/06 may step back, which their receivers drop with every timestamp.
	const consumer = producer.consume();
	await readFrames(streamOf(encoded, version), producer, { scale: SCALE, lengthFirst });
	producer.finish();
	let ts = 0;
	for (const { delta, payload } of frames) {
		const frame = await consumer.readFrame();
		ts += Number(delta);
		expect(frame?.payload).toEqual(new Uint8Array(payload));
		if (lengthFirst) expect(frame?.timestamp?.value).toBe(ts);
		else expect(frame?.timestamp).toEqual(Timestamp.unscaled(0));
	}
	expect(await consumer.readFrame()).toBeUndefined();

	// A compressed track's inflated size follows the timestamp delta, and the size still leads.
	const compressed = concat([frameHeader(version, 7n, 9, 2, lengthFirst, false), new Uint8Array([5, 6])]);
	const decoded = (await streamOf([compressed], version).decode(
		frameDecoder({ scale: SCALE, compress: true, lengthFirst, frameStart: 1 }),
	)) as WireFrame;
	expect(decoded.size).toBe(2);
	expect(decoded.inflated).toBe(9);
	expect(decoded.timestamp?.value).toBe(lengthFirst ? 7 : undefined);
	expect(decoded.payload).toEqual(new Uint8Array([5, 6]));
});

test.each([Version.DRAFT_06, Version.DRAFT_07])(
	"a plain FRAME over 32 MiB is refused at its header on %s",
	async (version) => {
		const lengthFirst = hasLengthFirst(version);
		// A stream's own decoder, since lite-07's knows its frame 0 carries no delta.
		const decode = () => frameDecoder({ scale: SCALE, lengthFirst });
		expect(MAX_FRAME_BYTES).toBe(32 * 1024 * 1024);
		// Only the header: the cap must not wait for any payload bytes.
		const header = (size: number) =>
			streamOf([frameHeader(version, 0n, undefined, size, lengthFirst, true)], version);
		expect(((await header(MAX_FRAME_BYTES).decode(decode())) as WireFrame).size).toBe(MAX_FRAME_BYTES);
		await expect(header(MAX_FRAME_BYTES + 1).decode(decode())).rejects.toThrow(FrameTooLarge);
		const producer = new Producer(0n);
		await expect(readFrames(header(MAX_FRAME_BYTES + 1), producer, { scale: SCALE, lengthFirst })).rejects.toThrow(
			FrameTooLarge,
		);
	},
);

test("a compressed FRAME is capped by its inflated size at its header", async () => {
	const version = Version.DRAFT_07;
	const decode = () => frameDecoder({ scale: SCALE, compress: true, lengthFirst: true, frameStart: 1 });
	// Only the header: the cap must not wait for any slice bytes.
	const header = (size: number, inflated: number, ...rest: Uint8Array[]) =>
		streamOf([frameHeader(version, 0n, inflated, size, true, false), ...rest], version);
	// A slice as large as DEFLATE makes a frame at the plain cap passes that cap, and is taken.
	const largest = Encoder.bound(MAX_FRAME_BYTES);
	expect(largest).toBeGreaterThan(MAX_FRAME_BYTES);
	const decoded = (await header(largest, MAX_FRAME_BYTES, new Uint8Array(largest)).decode(decode())) as WireFrame;
	expect(decoded.size).toBe(largest);
	expect(decoded.inflated).toBe(MAX_FRAME_BYTES);
	await expect(header(Encoder.bound(1000) + 1, 1000).decode(decode())).rejects.toThrow(FrameTooLarge);
	await expect(header(10, MAX_FRAME_BYTES + 1).decode(decode())).rejects.toThrow(FrameTooLarge);
});

// Lite-07 varints, as a Group Stream after its header carries them.
function lite07(...values: (number | bigint)[]): Uint8Array {
	return concat(values.map((value) => encodeVarint(value, Version.DRAFT_07)));
}

// What reading `bytes` as group `start`'s lite-07 frames resolves with, or the error it throws.
async function readLite07(bytes: Uint8Array, start = 0n, scale = SCALE): Promise<bigint | undefined | unknown> {
	const producer = new Producer(start);
	return readFrames(streamOf([bytes], Version.DRAFT_07), producer, { scale, lengthFirst: true }).catch(
		(err: unknown) => err,
	);
}

// A lite-07 GROUP_END, a Payload Length of 0 then the End, says where a whole group ends; a stream
// ending without one only closes it.
test("a lite-07 GROUP_END says where the group ends", async () => {
	const frame = [2, 7];
	expect(await readLite07(lite07(...frame, 0, 500))).toBe(500n);
	expect(await readLite07(lite07(...frame))).toBeUndefined();
});

// A publisher that stalls between GROUP_END and its FIN can't hold the read open: the group's own
// close, such as an abort or eviction, still ends it.
test("a lite-07 GROUP_END still waiting for its FIN stops once the group closes", async () => {
	const producer = new Producer(0n);
	const stream = new Reader(
		new ReadableStream<Uint8Array>({
			start(controller) {
				controller.enqueue(lite07(2, 7, 0, 500));
			},
		}),
		undefined,
		Version.DRAFT_07,
	);
	const consumer = producer.consume();
	const done = readFrames(stream, producer, { scale: SCALE, lengthFirst: true });
	// The frame and GROUP_END arrive together, so once the frame is read the FIN is all that's left.
	expect((await consumer.readFrame())?.payload).toEqual(new Uint8Array([7]));
	hooks.abortGroup(producer, new Error("evicted"));
	expect(await done).toBeUndefined();
});

// An End past the largest group end, anything after GROUP_END, or a GROUP_END before frame 0 on a
// stream from it is malformed. A malformed FRAME ends only its stream, so it is a stream error rather
// than a session's protocol violation.
test.each([
	["a byte after GROUP_END", lite07(2, 7, 0, 9, 0), 5n, SCALE],
	["a second GROUP_END", lite07(2, 7, 0, 9, 0, 9), 5n, SCALE],
	["a frame after GROUP_END", lite07(2, 7, 0, 9, 2, 0, 7), 5n, SCALE],
	["no frame before it", lite07(0, 9), 5n, SCALE],
] as const)("a lite-07 GROUP_END with %s is malformed", async (_, bytes, start, scale) => {
	const err = await readLite07(bytes, start, scale);
	expect(err).toBeInstanceOf(StreamError);
	expect((err as StreamError).code).toBe(StreamCode.MalformedTrack);
});

// A scale-less group past 2^53-1 is valid, but no timestamp here holds its frames' key, so it
// fails only its own stream, as unsupported rather than malformed.
test("a scale-less frame past the safe key range is unsupported", async () => {
	const err = await readLite07(lite07(2, 7), RESERVED - 1n, 0);
	expect(err).toBeInstanceOf(StreamError);
	expect((err as StreamError).code).toBe(StreamCode.NotSupported);
	expect(await readLite07(lite07(2, 7, 0, 2), BigInt(Number.MAX_SAFE_INTEGER), 0)).toBe(
		BigInt(Number.MAX_SAFE_INTEGER) + 2n,
	);
});

// A lite-07 GROUP_END's End is a delta from the last timestamp the stream carried: 0 ends the
// group at its last frame.
test("a lite-07 GROUP_END counts from the stream's last timestamp", async () => {
	expect(await readLite07(lite07(2, 7, 0, 0), 5n)).toBe(5n);
	expect(await readLite07(lite07(2, 7, 0, 3), 5n)).toBe(8n);
	// Frame 0 at the start, then one 40 later: End is 40 + 20 past the start.
	expect(await readLite07(lite07(2, 7, 2, 40, 8, 0, 20), 1000n)).toBe(1060n);
});

// Lite-07's frame 0 carries no delta, sitting at the Group Start; later ones count unsigned from the
// frame before. Before lite-07 the deltas are dropped, and a frame carries its group's key.
test("a lite-07 frame 0 sits at the group's start", async () => {
	const producer = new Producer(1000n);
	const consumer = producer.consume();
	await readFrames(streamOf([lite07(2, 7, 2, 33, 8)], Version.DRAFT_07), producer, {
		scale: SCALE,
		lengthFirst: true,
	});
	expect((await consumer.readFrame())?.timestamp?.value).toBe(1000);
	expect((await consumer.readFrame())?.timestamp?.value).toBe(1033);

	const older = new Producer(1000n);
	const read = older.consume();
	await readFrames(streamOf([encode([{ delta: 5000, payload: [7] }])]), older, { scale: SCALE });
	expect((await read.readFrame())?.timestamp).toEqual(Timestamp.unscaled(1000));
});

// A resumed stream (Frame Start above 0) has no frame 0, and counts its first unsigned delta from the
// group's start. One that read every frame to learn the end may carry none, its End then counting
// from the start. A Fetch Stream decodes with the fetched group's start the same way.
test("a resumed lite-07 stream counts its first delta from the group's start", async () => {
	const producer = new Producer(1000n);
	hooks.startGroup(producer, 3);
	const consumer = producer.consume();
	// Frame 3 sits 99 past the start, and the group ends 33 past it.
	const end = await readFrames(streamOf([lite07(2, 99, 7, 0, 33)], Version.DRAFT_07), producer, {
		scale: SCALE,
		lengthFirst: true,
	});
	expect(end).toBe(1132n);
	const frame = await consumer.readFrame();
	expect(frame?.payload).toEqual(new Uint8Array([7]));
	expect(frame?.timestamp?.value).toBe(1099);

	const empty = new Producer(1000n);
	hooks.startGroup(empty, 3);
	expect(
		await readFrames(streamOf([lite07(0, 140)], Version.DRAFT_07), empty, { scale: SCALE, lengthFirst: true }),
	).toBe(1140n);

	// A FETCH response's decoder is handed the fetched group's start the same way.
	const decode = frameDecoder({ scale: SCALE, start: 2000n, lengthFirst: true });
	const fetched = streamOf([lite07(2, 7, 0, 10)], Version.DRAFT_07);
	expect(((await fetched.decode(decode)) as WireFrame).timestamp?.value).toBe(2000);
	expect(await fetched.decode(decode)).toEqual({ end: 2010n });
});

// Lite-07 deltas are unsigned (non-decreasing, including zero ties), so GROUP_END counts from the
// last frame's timestamp.
test("a lite-07 group with monotonic deltas and ties ends from its last frame", async () => {
	const producer = new Producer(0n);
	const consumer = producer.consume();
	// Decode times 0, 33, 33, 66, and the group ends at 99.
	const bytes = lite07(2, 1, 2, 33, 2, 2, 0, 3, 2, 33, 4, 0, 33);
	const end = await readFrames(streamOf([bytes], Version.DRAFT_07), producer, { scale: SCALE, lengthFirst: true });
	expect(end).toBe(99n);
	const times = [];
	for (let i = 0; i < 4; i++) times.push((await consumer.readFrame())?.timestamp?.value);
	expect(times).toEqual([0, 33, 33, 66]);
	producer.finishAt(end as bigint);
});

// A lite-07 FRAME on a scale-less track carries no Timestamp Delta: its time is its group's start.
test("a scale-less lite-07 FRAME carries no timestamp", async () => {
	const producer = new Producer(9n);
	const consumer = producer.consume();
	const end = await readFrames(streamOf([lite07(2, 7, 2, 8, 0, 3)], Version.DRAFT_07), producer, {
		scale: 0,
		lengthFirst: true,
	});
	for (const payload of [7, 8]) {
		const frame = await consumer.readFrame();
		expect(frame?.payload).toEqual(new Uint8Array([payload]));
		expect(frame?.timestamp).toEqual(Timestamp.unscaled(9n));
	}
	// With no timestamps the End counts from the group's start.
	expect(end).toBe(12n);
	// The publisher writes no delta either.
	const header = frameHeader(Version.DRAFT_07, undefined, undefined, 1, true, true);
	expect(Array.from(header)).toEqual([2]);
});

// Lite-07 GROUP drops the Previous Start it once carried: Subscribe ID, Group Start, Frame Start.
// Lite-06 on carries the Frame Start.
test("a lite-07 GROUP carries its start and frame start", async () => {
	const encode = (version: Version, frameStart = 0) =>
		Writer.collect(version, (w) => new Group({ subscribe: 1n, key: 7n, frameStart }).encode(w, version));
	expect(Array.from(await encode(Version.DRAFT_07))).toEqual([3, 1, 7, 0]);
	expect(Array.from(await encode(Version.DRAFT_06))).toEqual([3, 1, 7, 0]);
	expect(Array.from(await encode(Version.DRAFT_06, 4))).toEqual([3, 1, 7, 4]);
	expect(Array.from(await encode(Version.DRAFT_07, 4))).toEqual([3, 1, 7, 4]);
	await expect(encode(Version.DRAFT_05, 4)).rejects.toThrow();

	const decode = (bytes: number[], version: Version) =>
		Group.decode(streamOf([new Uint8Array(bytes)], version), version);
	const group = await decode([3, 1, 7, 2], Version.DRAFT_07);
	expect([group.subscribe, group.key, group.frameStart]).toEqual([1n, 7n, 2]);
	expect((await decode([3, 1, 7, 0], Version.DRAFT_06)).frameStart).toBe(0);
});

// Stream end at the Payload Length ends a lite-07 group; within the rest of the header, it cut a frame.
test("a lite-07 stream ending at the Payload Length ends the group", async () => {
	const version = Version.DRAFT_07;
	const whole = concat([frameHeader(version, 0n, undefined, 1, true, true), new Uint8Array([7])]);
	const producer = new Producer(0n);
	await readFrames(streamOf([whole], version), producer, { scale: SCALE, lengthFirst: true });
	expect(producer.consume().frameCount).toBe(1);

	// Frame 1 on, a stream's frames carry a delta after the Payload Length.
	const cut = frameHeader(version, 1n, undefined, 1, true, false).subarray(0, 1);
	const resumed = new Producer(0n);
	hooks.startGroup(resumed, 1);
	// A clean FIN cannot have a reset verdict coming on the subscription.
	await expect(
		readFrames(streamOf([cut], version), resumed, { scale: SCALE, lengthFirst: true }),
	).rejects.toMatchObject({
		code: StreamCode.MalformedTrack,
		message: "unexpected end of stream",
	});
});

// A huge frame start, such as a FETCH's, numbers a frame past what a number counts exactly, which is
// refused as a protocol violation rather than counted wrong.
test("a lite-07 frame numbered past the safe integer range is refused", async () => {
	const version = Version.DRAFT_07;
	const frame = concat([frameHeader(version, 0n, undefined, 1, true, false), new Uint8Array([7])]);
	const start = Number.MAX_SAFE_INTEGER - 1;
	const producer = new Producer(0n);
	hooks.startGroup(producer, start);
	const err = await readFrames(streamOf([frame, frame], version), producer, { scale: SCALE, lengthFirst: true }).then(
		() => undefined,
		(err: unknown) => err,
	);
	expect(err).toBeInstanceOf(ProtocolViolation);
	expect(producer.consume().frameCount).toBe(Number.MAX_SAFE_INTEGER);
});

// Mirrors the Rust `Group::MAX_SIZE` test.
test("a GROUP header is capped at three of the longest varints", async () => {
	const decode = (body: Uint8Array) => {
		const wire = concat([encodeVarint(body.byteLength, Version.DRAFT_07), body]);
		return Group.decode(new Reader(undefined, wire, Version.DRAFT_07), Version.DRAFT_07);
	};
	// Each field spelled as a 9-byte varint, its lead byte all ones.
	const field = [0xff, 0, 0, 0, 0, 0, 0, 0, 5];
	const longest = await decode(new Uint8Array([...field, ...field, ...field]));
	expect([longest.subscribe, longest.key, longest.frameStart]).toEqual([5n, 5n, 5]);
	// Refused at the length prefix, before the body is read.
	await expect(decode(new Uint8Array(28))).rejects.toThrow("message too large: 28 bytes (max 27)");
});

test.each(["none", "deflate"] as const)("a cached %s frame keeps none of its chunk", async (compression) => {
	const compress = compression === "deflate";
	const producer = new Producer(0n);
	hooks.bindGroupCompression(producer, compress);
	const consumer = producer.consume();
	const plain = new Uint8Array(8).fill(7);
	const encoder = new Encoder();
	const payloads = [0, 1].map(() => (compress ? encoder.frame(plain) : plain));
	const chunk = concat(
		payloads.flatMap((payload) => [new Uint8Array([...(compress ? [plain.length] : []), payload.length]), payload]),
	);
	await readFrames(streamOf([chunk]), producer, { scale: 0, compress });
	for (const payload of payloads) {
		const read = await hooks.readGroupFrame(consumer, compress);
		expect(read?.frame.payload).toEqual(payload);
		expect(read?.frame.payload.buffer.byteLength).toBe(payload.length);
	}
	consumer.close();
});
