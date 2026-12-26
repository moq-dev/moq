import { afterEach, beforeEach, expect, spyOn, test } from "bun:test";
import { Duration, Elapsed, type Installed, Instant, timeout } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Time, Track } from "@moq/net";
import { hooks } from "../../../net/src/internal.ts";
import { Consumer, type Read } from "./consumer.ts";
import { encodeFrame, Format } from "./legacy.ts";
import type { Frame } from "./types.ts";

// Counts decoded samples, so a test can tell how many the consumer holds ahead of its reads.
class Counting extends Format {
	decoded = 0;

	override decode(frame: Uint8Array): Frame[] {
		const frames = super.decode(frame);
		this.decoded += frames.length;
		return frames;
	}
}

const PAYLOAD = new Uint8Array([0xde, 0xad]);

// Let the consumer's group tasks run until they park: on a read, or on a full max buffer.
const flush = () => new Promise<void>((resolve) => setImmediate(resolve));

function write(group: { writeFrame(frame: { payload: Uint8Array; timestamp: Time.Timestamp }): void }, ts: number) {
	group.writeFrame({ payload: encodeFrame(PAYLOAD, Duration.micros(ts)), timestamp: Time.Timestamp.fromMicros(ts) });
}

// The most frames the consumer may hold: past the max buffer, one more wire frame. Each held frame
// costs at least its payload and its own entry.
function maxHeld(maxBuffer: number): number {
	return Math.ceil(maxBuffer / (64 + PAYLOAD.byteLength)) + 1;
}

// Read every item. With `bounded`, check after each, once decoding has caught up, that the consumer
// holds no more than the max buffer allows, which only holds while no skip drops decoded frames unread.
async function readAll(consumer: Consumer, format: Counting, bounded?: number): Promise<Read[]> {
	const reads: Read[] = [];
	let delivered = 0;
	for (;;) {
		const read = await consumer.next();
		await flush();
		if (read === undefined) return reads;
		reads.push(read);
		if (read.kind === "frame") delivered++;
		if (bounded !== undefined) expect(format.decoded - delivered).toBeLessThanOrEqual(maxHeld(bounded));
	}
}

let clock: Manual;
let installed: Installed;
beforeEach(() => {
	clock = new Manual();
	installed = clock.install();
});
afterEach(() => {
	installed.close();
});

function timestamps(reads: Read[]): number[] {
	return reads.flatMap((read) => (read.kind === "frame" ? [read.frame.timestamp.asMicros()] : []));
}

test("Consumer holds frames sharing a timestamp within the max buffer", async () => {
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const maxBuffer = 4096;
	const format = new Counting("data");
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(track.subscribe({ ranges: [{}] }), {
		format,
		delay: { max: Duration.millis(5_000) },
		maxBuffer,
	});
	try {
		// Frames packed into one timestamp have no span, so the age budget never skips the stalled
		// group they queue behind. They fill the max buffer instead, which skips it once its one frame
		// is read, so nothing decoded is dropped.
		const stalled = hooks.createEmpty(track, 0n);
		write(stalled, 0);
		const packed = hooks.createEmpty(track, 1n);
		for (let i = 0; i < 2_000; i++) write(packed, 10_000);
		packed.finish();
		track.finish();

		const reads = await readAll(consumer, format, maxBuffer);
		const ts = timestamps(reads);
		expect(ts.length).toBe(1 + 2_000);
		expect(ts.at(0)).toBe(0);
		expect(ts.at(-1)).toBe(10_000);
		// The stalled group's tail is lost.
		expect(reads[1]?.kind).toBe("gap");
	} finally {
		consumer.close();
		track.close();
		warn.mockRestore();
	}
});

test("Consumer holds many groups within the max buffer and reaches the live edge", async () => {
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const maxBuffer = 8192;
	const format = new Counting("data");
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(track.subscribe({ ranges: [{}] }), {
		format,
		delay: { max: Duration.millis(100) },
		maxBuffer,
	});
	try {
		const stalled = hooks.createEmpty(track, 0n);
		write(stalled, 0);
		for (let g = 1n; g <= 500n; g++) {
			const group = hooks.createEmpty(track, g);
			write(group, Number(g) * 1_000);
			group.finish();
		}
		track.finish();

		// The groups' overhead and first frames fill the max buffer, and the rest wait unpulled.
		await flush();
		expect(format.decoded).toBeLessThanOrEqual(maxHeld(maxBuffer));
		expect(format.decoded).toBeGreaterThan(1);

		const reads = await readAll(consumer, format);
		const ts = timestamps(reads);
		expect(ts.at(0)).toBe(0);
		expect(ts.at(-1)).toBe(500_000);
	} finally {
		consumer.close();
		track.close();
		warn.mockRestore();
	}
});

test("Consumer skips a stalled group once group overhead alone fills the max buffer", async () => {
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const format = new Counting("data");
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(track.subscribe({ ranges: [{}] }), {
		format,
		delay: { max: Duration.millis(5_000) },
		// Two groups' overhead, so nothing past the stalled head would decode without its successor leading.
		maxBuffer: 512,
	});
	try {
		const stalled = hooks.createEmpty(track, 0n);
		write(stalled, 0);
		const next = hooks.createEmpty(track, 1n);
		write(next, 10_000);
		next.finish();

		expect(await consumer.next()).toMatchObject({ kind: "frame", frame: { timestamp: Duration.micros(0) } });
		expect(await consumer.next()).toMatchObject({ kind: "gap" });
		expect(await consumer.next()).toMatchObject({ kind: "frame", frame: { timestamp: Duration.micros(10_000) } });
	} finally {
		consumer.close();
		track.close();
		warn.mockRestore();
	}
});

test("Consumer reaches a readable group past a stalled successor once group overhead fills the max buffer", async () => {
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const format = new Counting("data");
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(track.subscribe({ ranges: [{}] }), {
		format,
		delay: { max: Duration.ZERO },
		// Three groups' overhead: the readable group cannot decode until the stalled ones are moved past.
		maxBuffer: 768,
	});
	try {
		const stalled = hooks.createEmpty(track, 0n);
		write(stalled, 0);
		hooks.createEmpty(track, 1n);
		const readable = hooks.createEmpty(track, 2n);
		write(readable, 10_000);
		write(readable, 20_000);
		readable.finish();

		expect(await consumer.next()).toMatchObject({ kind: "frame", frame: { timestamp: Duration.micros(0) } });
		expect(await consumer.next()).toMatchObject({ kind: "gap" });
		expect(await consumer.next()).toMatchObject({ kind: "frame", frame: { timestamp: Duration.micros(10_000) } });
		expect(await consumer.next()).toMatchObject({ kind: "frame", frame: { timestamp: Duration.micros(20_000) } });
	} finally {
		consumer.close();
		track.close();
		warn.mockRestore();
	}
});

test("Consumer admits reads completing together one at a time against the max buffer", async () => {
	const format = new Counting("data");
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(track.subscribe({ ranges: [{}] }), {
		format,
		delay: { max: Duration.millis(5_000) },
		maxBuffer: 4096,
	});
	try {
		// Ten open groups park on their first read with room to spare, then large frames land in all of
		// them at once.
		const groups = Array.from({ length: 10 }, (_, sequence) => hooks.createEmpty(track, BigInt(sequence)));
		await flush();
		const large = new Uint8Array(2_000);
		for (const [i, group] of groups.entries()) {
			group.writeFrame({
				payload: encodeFrame(large, Duration.micros(0)),
				timestamp: Time.Timestamp.fromMicros(i),
			});
		}
		await flush();

		// The first decode fills the max buffer, so only the head may decode past it.
		expect(format.decoded).toBeLessThanOrEqual(2);
	} finally {
		consumer.close();
		track.close();
	}
});

// Keeps one byte of each decoded payload, a view of a wire frame mostly made of header, as LOC's is
// behind a large property block.
class Header extends Format {
	override decode(frame: Uint8Array): Frame[] {
		return super.decode(frame).map((decoded) => ({ ...decoded, payload: decoded.payload.subarray(0, 1) }));
	}
}

test("Consumer charges a small view of a large wire frame the wire frame", async () => {
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(track.subscribe({ ranges: [{}] }), {
		format: new Header("data"),
		delay: { max: Duration.millis(5_000) },
		maxBuffer: 16 * 1024,
	});
	try {
		const stalled = hooks.createEmpty(track, 0n);
		write(stalled, 0);
		const padded = hooks.createEmpty(track, 1n);
		const padding = new Uint8Array(60_000);
		for (let i = 0; i < 8; i++) {
			padded.writeFrame({
				payload: encodeFrame(padding, Duration.micros(10_000 + i)),
				timestamp: Time.Timestamp.fromMicros(10_000 + i),
			});
		}
		padded.finish();

		// The padded frames fill the max buffer behind the stalled group, which moves the cursor on to them.
		// Charging only the one byte views, the buffer never fills and the reader waits on the stall.
		expect(await within(consumer.next())).toMatchObject({
			kind: "frame",
			frame: { timestamp: Duration.micros(0) },
		});
		expect(await within(consumer.next())).toMatchObject({ kind: "gap" });
		for (let i = 0; i < 8; i++) {
			expect(await within(consumer.next())).toMatchObject({
				kind: "frame",
				frame: { timestamp: Duration.micros(10_000 + i) },
			});
		}
	} finally {
		consumer.close();
		track.close();
		warn.mockRestore();
	}
});

test("Consumer stamps frames the max buffer held back with when they landed, not when they decoded", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(track.subscribe({ ranges: [{}] }), {
		format: new Format("data"),
		delay: { max: Duration.millis(5_000) },
		// One group's overhead and one frame: the second frame waits in the transport until the first is read.
		maxBuffer: 300,
	});
	try {
		const group = hooks.createEmpty(track, 0n);
		write(group, 0);
		await clock.advance(Duration.millis(250));
		write(group, 10_000);
		group.finish();
		track.finish();
		// The reader is slow: nothing is read until well after both frames landed.
		await clock.advance(Duration.millis(750));

		expect(await consumer.next()).toMatchObject({
			kind: "frame",
			frame: { timestamp: Duration.micros(0), arrival: Instant.ZERO },
		});
		expect(await consumer.next()).toMatchObject({
			kind: "frame",
			frame: { timestamp: Duration.micros(10_000), arrival: Instant.ZERO.saturatingAdd(Duration.millis(250)) },
		});
	} finally {
		consumer.close();
		track.close();
	}
});

test("Consumer expires a hole behind a full max buffer from when the group past it landed", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(track.subscribe({ ranges: [{}] }), {
		format: new Format("data"),
		delay: { max: Duration.millis(500) },
		// Two groups' overhead: group 3 waits in the transport until groups 0 and 1 are read.
		maxBuffer: 512,
	});
	try {
		for (const sequence of [0n, 1n]) {
			const group = hooks.createEmpty(track, sequence);
			write(group, Number(sequence) * 10_000);
			group.finish();
		}
		const marker = hooks.createEmpty(track, 3n);
		marker.writeFrame({ payload: new Uint8Array(), timestamp: Time.Timestamp.fromMicros(30_000) });
		marker.finish();
		// The reader is slow: the hole before group 3 expired before anything is read.
		await clock.advance(Duration.millis(1_000));

		expect(await within(consumer.next())).toMatchObject({ kind: "frame", group: 0n });
		expect(await within(consumer.next())).toMatchObject({ kind: "frame", group: 1n });
		expect(await within(consumer.next())).toMatchObject({ kind: "gap" });
		expect(await within(consumer.next())).toMatchObject({ kind: "end", group: 3n });
	} finally {
		consumer.close();
		track.close();
	}
});

// Judged against the publisher's largest, since a full max buffer leaves the newest groups in the
// transport. Mirrors the Rust `a_paused_reader_resumes_within_its_max_delay`.
for (const maxBuffer of [0, undefined]) {
	test(`a paused reader resumes within its max delay with a ${maxBuffer ?? "default"} byte max buffer`, async () => {
		const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
		const max = Duration.millis(500);
		const consumer = new Consumer(track.subscribe({ ranges: [{ start: { live: { min: null, max } } }] }), {
			format: new Format("video"),
			delay: { max },
			maxBuffer,
		});
		const put = (ts: number) => {
			const timestamp = Time.Timestamp.fromMicros(ts);
			const group = track.appendGroup({ payload: encodeFrame(PAYLOAD, Duration.micros(ts)), timestamp });
			group.finishAt(BigInt(ts + 100_000));
		};
		try {
			put(0);
			expect(await consumer.next()).toMatchObject({ kind: "frame", frame: { timestamp: Duration.micros(0) } });
			for (let group = 1; group <= 20; group++) put(group * 100_000);
			track.finish();
			// Each ends where the next begins, so 1.5 s is the first to end within 500 ms of 2 s. A full
			// buffer had already taken in the group being read and its successor.
			const held = maxBuffer === 0 ? [100_000, 200_000] : [];
			const read = timestamps(await readAll(consumer, new Counting("video")));
			expect(read).toEqual([...held, 1_500_000, 1_600_000, 1_700_000, 1_800_000, 1_900_000, 2_000_000]);
		} finally {
			consumer.close();
			track.close();
		}
	});
}

test("a full max buffer sheds late groups that declare no end", async () => {
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const max = Duration.millis(100);
	const consumer = new Consumer(track.subscribe({ ranges: [{ start: { live: { min: null, max } } }] }), {
		format: new Format("video"),
		delay: { max },
		maxBuffer: 0,
	});
	const put = (ts: number) => {
		const timestamp = Time.Timestamp.fromMicros(ts);
		track.appendGroup({ payload: encodeFrame(PAYLOAD, Duration.micros(ts)), timestamp }).finish();
	};
	try {
		put(0);
		expect(await consumer.next()).toMatchObject({ kind: "frame", frame: { timestamp: Duration.micros(0) } });
		for (let group = 1; group <= 500; group++) put(group * 1_000);
		track.finish();
		// The buffer had taken in the group being read and its successor. The rest resumes at the first
		// group to end within 100 ms of the newest.
		const read = timestamps(await readAll(consumer, new Counting("video")));
		expect(read.slice(0, 3)).toEqual([1_000, 2_000, 400_000]);
		expect(read.length).toBe(2 + 101);
	} finally {
		consumer.close();
		track.close();
	}
});

for (const maxBuffer of [0, 256]) {
	test(`Consumer moves past a stalled group with a ${maxBuffer} byte max buffer`, async () => {
		const warn = spyOn(console, "warn").mockImplementation(() => {});
		const track = hooks.pendingTrack("test");
		const consumer = new Consumer(track.subscribe({ ranges: [{}] }), {
			format: new Format("data"),
			delay: { max: Duration.millis(5_000) },
			// No more than one group's overhead: the successor is pulled anyway, so the head can be skipped.
			maxBuffer,
		});
		try {
			const stalled = hooks.createEmpty(track, 0n);
			write(stalled, 0);
			const next = hooks.createEmpty(track, 1n);
			write(next, 10_000);
			next.finish();

			expect(await consumer.next()).toMatchObject({ kind: "frame", frame: { timestamp: Duration.micros(0) } });
			expect(await consumer.next()).toMatchObject({ kind: "gap" });
			expect(await consumer.next()).toMatchObject({
				kind: "frame",
				frame: { timestamp: Duration.micros(10_000) },
			});
		} finally {
			consumer.close();
			track.close();
			warn.mockRestore();
		}
	});
}

test("Consumer moves past a stalled backlog group below the cursor once the max buffer is full", async () => {
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(track.subscribe({ ranges: [{}] }), {
		format: new Format("data"),
		delay: { max: Duration.millis(5_000) },
		// Two groups' overhead: the backlog group and the active one leave no room for the newer group.
		maxBuffer: 512,
	});
	try {
		const active = hooks.createEmpty(track, 3n);
		write(active, 30_000);
		expect(await consumer.next()).toMatchObject({ kind: "frame", group: 3n });

		hooks.createEmpty(track, 1n);
		const newer = hooks.createEmpty(track, 4n);
		write(newer, 40_000);
		newer.finish();

		expect(await consumer.next()).toMatchObject({ kind: "gap" });
		expect(await consumer.next()).toMatchObject({
			kind: "frame",
			group: 4n,
			frame: { timestamp: Duration.micros(40_000) },
		});
	} finally {
		consumer.close();
		track.close();
		warn.mockRestore();
	}
});

test("Consumer reads what a promoted head already holds before skipping it under pressure", async () => {
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(track.subscribe({ ranges: [{}] }), {
		format: new Format("data"),
		delay: { max: Duration.millis(5_000) },
		maxBuffer: 1024,
	});
	try {
		const stalled = hooks.createEmpty(track, 0n);
		write(stalled, 0);
		expect(await consumer.next()).toMatchObject({ kind: "frame", group: 0n });

		// A later group's large frame fills the max buffer, then a frame lands in the group between,
		// stamped on the wire before the later group's.
		const between = hooks.createEmpty(track, 1n);
		const later = hooks.createEmpty(track, 2n);
		later.writeFrame({
			payload: encodeFrame(new Uint8Array(2_000), Duration.micros(20_000)),
			timestamp: Time.Timestamp.fromMicros(20_000),
		});
		await flush();
		write(between, 10_000);

		// Group 0 is skipped, but group 1 is read once promoted rather than skipped before its task runs.
		expect(await consumer.next()).toMatchObject({ kind: "gap" });
		expect(await consumer.next()).toMatchObject({
			kind: "frame",
			group: 1n,
			frame: { timestamp: Duration.micros(10_000) },
		});
	} finally {
		consumer.close();
		track.close();
		warn.mockRestore();
	}
});

// Settle `promise` within a second, so a reader that hangs fails the test instead of timing it out.
async function within<T>(promise: Promise<T>): Promise<T> {
	try {
		return await timeout(Duration.millis(1_000), promise);
	} catch (error) {
		if (error instanceof Elapsed) throw new Error("the reader hung");
		throw error;
	}
}

test("Consumer raises a malformed frame in a head promoted under pressure", async () => {
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(track.subscribe({ ranges: [{}] }), {
		format: new Format("data"),
		delay: { max: Duration.millis(5_000) },
		maxBuffer: 1024,
	});
	try {
		const stalled = hooks.createEmpty(track, 0n);
		write(stalled, 0);
		expect(await consumer.next()).toMatchObject({ kind: "frame", group: 0n });

		// A later group's large frame fills the max buffer, then a malformed frame lands in the open group between.
		const between = hooks.createEmpty(track, 1n);
		const later = hooks.createEmpty(track, 2n);
		later.writeFrame({
			payload: encodeFrame(new Uint8Array(2_000), Duration.micros(20_000)),
			timestamp: Time.Timestamp.fromMicros(20_000),
		});
		await flush();
		between.writeFrame({ payload: new Uint8Array([0x80]), timestamp: Time.Timestamp.fromMicros(10_000) });

		// Group 0 is skipped, and group 1's decode error ends the reader rather than leaving it waiting.
		await expect(within(consumer.next())).rejects.toThrow("buffer too short");
	} finally {
		consumer.close();
		track.close();
		warn.mockRestore();
	}
});

test("Consumer raises a malformed group an age skip passes after the track finished", async () => {
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(track.subscribe({ ranges: [{}] }), {
		format: new Format("data"),
		delay: { max: Duration.millis(500) },
	});
	try {
		const first = hooks.createEmpty(track, 0n);
		write(first, 0);
		first.finish();
		const malformed = hooks.createEmpty(track, 1n);
		const later = hooks.createEmpty(track, 2n);
		track.finish();
		expect(await within(consumer.next())).toMatchObject({ kind: "frame", group: 0n });
		await flush();

		// Group 1 holds a valid frame then a malformed one, and group 2 starts a whole max delay behind
		// its own newest frame, so the next read's decode skips group 1 for its age.
		write(malformed, 10_000);
		malformed.writeFrame({ payload: new Uint8Array([0x80]), timestamp: Time.Timestamp.fromMicros(20_000) });
		write(later, 2_000_000);
		write(later, 2_500_000);
		await expect(within(consumer.next())).rejects.toThrow("buffer too short");
	} finally {
		consumer.close();
		track.close();
		warn.mockRestore();
	}
});

test("Consumer reads a finished marker group's end before skipping under pressure", async () => {
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const track = new Track.Producer("test", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(track.subscribe({ ranges: [{}] }), {
		format: new Format("data"),
		delay: { max: Duration.millis(5_000) },
		maxBuffer: 1024,
	});
	try {
		const stalled = hooks.createEmpty(track, 0n);
		write(stalled, 0);
		expect(await consumer.next()).toMatchObject({ kind: "frame", group: 0n });

		// A later group's large frame fills the max buffer, then the group between finishes as a data marker.
		const between = hooks.createEmpty(track, 1n);
		const later = hooks.createEmpty(track, 2n);
		later.writeFrame({
			payload: encodeFrame(new Uint8Array(2_000), Duration.micros(20_000)),
			timestamp: Time.Timestamp.fromMicros(20_000),
		});
		await flush();
		between.writeFrame({ payload: new Uint8Array(), timestamp: Time.Timestamp.fromMicros(10_000) });
		between.finish();

		// Group 0 is skipped, and group 1 declares its end before group 2 is read.
		expect(await within(consumer.next())).toMatchObject({ kind: "gap" });
		expect(await within(consumer.next())).toMatchObject({ kind: "end", group: 1n });
		expect(await within(consumer.next())).toMatchObject({
			kind: "frame",
			group: 2n,
			frame: { timestamp: Duration.micros(20_000) },
		});
	} finally {
		consumer.close();
		track.close();
		warn.mockRestore();
	}
});

test("Consumer reads a group whose frame fails to read as cut short while the reader waits", async () => {
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const track = hooks.pendingTrack("test");
	const consumer = new Consumer(track.subscribe({ ranges: [{}] }), {
		format: new Format("data"),
		delay: { max: Duration.millis(5_000) },
	});
	try {
		const stalled = hooks.createEmpty(track, 0n);
		write(stalled, 0);
		expect(await consumer.next()).toMatchObject({ kind: "frame", group: 0n });
		const next = hooks.createEmpty(track, 1n);
		write(next, 10_000);
		next.finish();

		// The reader parks on group 0, then a frame lands whose payload fails once read, as a compressed
		// slice that will not inflate does. The read that takes it fails the group.
		const pending = within(consumer.next());
		await flush();
		const payload = encodeFrame(PAYLOAD, Duration.micros(5_000));
		let armed = false;
		stalled.writeFrame({
			get payload() {
				if (armed) throw new Error("the slice will not inflate");
				return payload;
			},
			timestamp: Time.Timestamp.fromMicros(5_000),
		});
		armed = true;

		expect(await pending).toMatchObject({ kind: "gap" });
		expect(await within(consumer.next())).toMatchObject({
			kind: "frame",
			group: 1n,
			frame: { timestamp: Duration.micros(10_000) },
		});
	} finally {
		consumer.close();
		track.close();
		warn.mockRestore();
	}
});
