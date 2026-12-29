import { afterEach, beforeEach, expect, test } from "bun:test";
import { Duration, type Installed } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Errors as NetError, Time, Track, Varint } from "@moq/net";
import { Format, Producer } from "./legacy.ts";

// Frozen: nothing here waits on time.
let installed: Installed;
beforeEach(() => {
	installed = new Manual().install();
});
afterEach(() => installed.close());

// A track at `scale` rather than hang's pinned microseconds, holding every group for the reader.
function track(scale: Time.Timescale): Track.Producer {
	return new Track.Producer("legacy", { timescale: scale, maxAge: null });
}

// Every group the producer wrote: its start, whole end, and each frame's wire timestamp.
async function groups(subscriber: Track.Subscriber) {
	const out: { start: bigint; end?: bigint; frames: number[] }[] = [];
	for (;;) {
		const group = await subscriber.recvGroup();
		if (!group) return out;
		const frames: number[] = [];
		for (;;) {
			const frame = await group.readFrame();
			if (!frame) break;
			frames.push(Varint.decode(frame.payload)[0]);
		}
		out.push({ start: group.start, end: group.end, frames });
	}
}

test("Legacy Producer keys groups in a millisecond track's timescale", async () => {
	const media = track(Time.Timescale.MILLI);
	const subscriber = media.subscribe({ ranges: [{ order: "ascending" }] });
	const producer = new Producer(media, new Format("video"));
	producer.encode(new Uint8Array([1]), Duration.micros(1_400), true);
	// The same millisecond as the open group's start, so it continues that group.
	producer.encode(new Uint8Array([1]), Duration.micros(1_900), true);
	producer.encode(new Uint8Array([1]), Duration.micros(34_700), true);
	producer.encode(new Uint8Array([1]), Duration.micros(68_100), false);
	producer.discontinuity();
	producer.finish();

	expect(await groups(subscriber)).toEqual([
		{ start: 1n, end: 34n, frames: [1_400, 1_900] },
		{ start: 34n, end: 69n, frames: [34_700, 68_100] },
		// The discontinuity must start after the last frame's tick.
		{ start: 69n, end: undefined, frames: [69_000] },
	]);
});

test("keyframes sharing a delta's tick continue the group or move past a cut", async () => {
	const media = track(Time.Timescale.MILLI);
	const subscriber = media.subscribe({ ranges: [{ order: "ascending" }] });
	const producer = new Producer(media, new Format("video"));
	producer.encode(new Uint8Array([1]), Duration.micros(0), true);
	producer.encode(new Uint8Array([2]), Duration.micros(2_100), false);
	producer.encode(new Uint8Array([3]), Duration.micros(2_200), true);
	producer.cut(Duration.micros(2_300));
	producer.encode(new Uint8Array([4]), Duration.micros(2_400), true);
	producer.finish();
	expect(await groups(subscriber)).toEqual([
		{ start: 0n, end: 2n, frames: [0, 2_100, 2_200] },
		{ start: 3n, end: undefined, frames: [3_000] },
	]);
});

test("Legacy Producer keys groups in a nanosecond track's timescale", async () => {
	const media = track(Time.Timescale.NANO);
	const subscriber = media.subscribe({ ranges: [{ order: "ascending" }] });
	const producer = new Producer(media, new Format("video"));
	producer.encode(new Uint8Array([1]), Duration.micros(1_000), true);
	producer.encode(new Uint8Array([1]), Duration.micros(2_000), true);
	producer.discontinuity(Duration.micros(3_000));
	producer.finish();

	expect(await groups(subscriber)).toEqual([
		{ start: 1_000_000n, end: 2_000_000n, frames: [1_000] },
		{ start: 2_000_000n, end: 3_000_000n, frames: [2_000] },
		{ start: 3_000_000n, end: undefined, frames: [3_000] },
	]);
});

test("Legacy Producer ends an audio group whole at its discontinuity marker", async () => {
	const media = track(Time.Timescale.MICRO);
	const subscriber = media.subscribe({ ranges: [{ order: "ascending" }] });
	const producer = new Producer(media, new Format("audio"));
	producer.encode(new Uint8Array([1]), Duration.micros(0), true);
	producer.encode(new Uint8Array([1]), Duration.micros(20_000), false);
	producer.discontinuity(Duration.micros(40_000));
	// Resumed right where the content stopped.
	producer.encode(new Uint8Array([1]), Duration.micros(40_000), true);
	producer.finish();

	const published = await groups(subscriber);
	expect(published).toEqual([
		// Audio writes no end marker, so the marker group starts a unit before the end, and this
		// group ends whole there.
		{ start: 0n, end: 39_999n, frames: [0, 20_000] },
		{ start: 39_999n, end: undefined, frames: [39_999] },
		{ start: 40_000n, end: undefined, frames: [40_000] },
	]);
});

test("Legacy Producer resets a queued video group and restarts on a keyframe", async () => {
	const media = track(Time.Timescale.MICRO);
	const subscriber = media.subscribe({ ranges: [{ order: "ascending" }] });
	const producer = new Producer(media, new Format("video"));
	producer.encode(new Uint8Array([1]), Duration.micros(0), true);
	producer.encode(new Uint8Array([2]), Duration.micros(10_000), false);
	producer.reset();
	producer.encode(new Uint8Array([3]), Duration.micros(20_000), true);
	producer.encode(new Uint8Array([4]), Duration.micros(30_000), false);
	producer.finish();

	const first = await subscriber.recvGroup();
	if (!first) throw new Error("expected the resumed group");
	expect(first.start).toBe(20_000n);
	expect(Varint.decode((await first.readFrame())?.payload ?? new Uint8Array())[0]).toBe(20_000);
	expect(Varint.decode((await first.readFrame())?.payload ?? new Uint8Array())[0]).toBe(30_000);
	expect(await first.readFrame()).toBeUndefined();
	const second = await subscriber.recvGroup();
	expect(second).toBeUndefined();
});

// A cut ends its group whole without a marker, and its span runs to that end: a lite-07 relay that
// has the group's End treats any start inside the span as skipped, so nothing later starts there.
test("Legacy Producer starts nothing inside the span of a group a cut ended", async () => {
	const media = track(Time.Timescale.MICRO);
	const subscriber = media.subscribe({ ranges: [{ order: "ascending" }] });
	const producer = new Producer(media, new Format("audio"));
	producer.encode(new Uint8Array([1]), Duration.micros(0), true);
	producer.encode(new Uint8Array([1]), Duration.micros(20_000), false);
	producer.cut(Duration.micros(40_000));
	producer.discontinuity(Duration.micros(40_000));
	producer.encode(new Uint8Array([1]), Duration.micros(60_000), true);
	producer.encode(new Uint8Array([1]), Duration.micros(80_000), false);
	// Estimated from the cadence: 100 ms.
	producer.cut();
	producer.encode(new Uint8Array([1]), Duration.micros(90_000), true);
	producer.cut();
	producer.discontinuity();
	producer.encode(new Uint8Array([1]), Duration.micros(110_000), true);
	producer.finish();

	expect(await groups(subscriber)).toEqual([
		{ start: 0n, end: 40_000n, frames: [0, 20_000] },
		// Not a unit before the break, which the group the cut ended still spans.
		{ start: 40_000n, end: undefined, frames: [40_000] },
		{ start: 60_000n, end: 100_000n, frames: [60_000, 80_000] },
		// Resumed below the estimated end, so stamped at it.
		{ start: 100_000n, end: 120_000n, frames: [100_000] },
		// The marker starts at the estimated end, and the keyframe below it lands past both.
		{ start: 120_000n, end: undefined, frames: [120_000] },
		{ start: 120_001n, end: undefined, frames: [120_001] },
	]);
});

test("Legacy Producer starts a keyframe inside a cut group's span at its end", async () => {
	const media = track(Time.Timescale.MICRO);
	const subscriber = media.subscribe({ ranges: [{ order: "ascending" }] });
	const producer = new Producer(media, new Format("audio"));
	producer.encode(new Uint8Array([1]), Duration.micros(0), true);
	producer.encode(new Uint8Array([1]), Duration.micros(20_000), false);
	producer.cut(Duration.micros(40_000));
	// Past the newest frame but inside the span the cut ended whole, as Rust's producer moves it.
	producer.encode(new Uint8Array([1]), Duration.micros(30_000), true);
	producer.encode(new Uint8Array([1]), Duration.micros(50_000), false);
	producer.finish();

	expect(await groups(subscriber)).toEqual([
		{ start: 0n, end: 40_000n, frames: [0, 20_000] },
		{ start: 40_000n, end: 70_000n, frames: [40_000, 50_000] },
	]);
});

test("Legacy Producer cuts a moved keyframe's group at its source end", async () => {
	const media = track(Time.Timescale.MICRO);
	const subscriber = media.subscribe({ ranges: [{ order: "ascending" }] });
	const producer = new Producer(media, new Format("audio"));
	producer.encode(new Uint8Array([1]), Duration.micros(0), true);
	producer.encode(new Uint8Array([1]), Duration.micros(20_000), false);
	producer.cut(Duration.micros(40_000));
	// Moved to 40 ms, past where this 5 ms packet ends on the source timeline.
	producer.encode(new Uint8Array([1]), Duration.micros(30_000), true);
	// Below the keyframe's source timestamp is still below a frame of the group.
	expect(() => producer.cut(Duration.micros(25_000))).toThrow();
	producer.cut(Duration.micros(35_000));
	producer.encode(new Uint8Array([1]), Duration.micros(60_000), true);
	producer.finish();

	expect(await groups(subscriber)).toEqual([
		{ start: 0n, end: 40_000n, frames: [0, 20_000] },
		{ start: 40_000n, end: undefined, frames: [40_000] },
		{ start: 60_000n, end: 80_000n, frames: [60_000] },
	]);
});

test("Legacy Producer refuses a source end below a later frame of a moved keyframe's group", async () => {
	const media = track(Time.Timescale.MICRO);
	const producer = new Producer(media, new Format("audio"));
	producer.encode(new Uint8Array([1]), Duration.micros(0), true);
	producer.cut(Duration.micros(40_000));
	// Moved to 40 ms; the frame after it presents at its own 37 ms.
	producer.encode(new Uint8Array([1]), Duration.micros(30_000), true);
	producer.encode(new Uint8Array([1]), Duration.micros(37_000), false);
	expect(() => producer.cut(Duration.micros(35_000))).toThrow();
	producer.cut(Duration.micros(42_000));
	producer.finish();
});

test("Legacy Producer starts video resuming at a discontinuity's end past its marker", async () => {
	for (const [scale, at] of [
		[Time.Timescale.MICRO, 33_001],
		[Time.Timescale.MILLI, 34_000],
	] as const) {
		const media = track(scale);
		const subscriber = media.subscribe({ ranges: [{ order: "ascending" }] });
		const producer = new Producer(media, new Format("video"));
		producer.encode(new Uint8Array([1]), Duration.micros(0), true);
		producer.discontinuity(Duration.micros(33_000));
		// Resumed right where the content stopped, which the marker starts at.
		producer.encode(new Uint8Array([1]), Duration.micros(33_000), true);
		producer.finish();

		const key = (micros: number) => BigInt(Time.floorAt(Time.Timestamp.fromMicros(micros), scale));
		expect(await groups(subscriber)).toEqual([
			{ start: 0n, end: key(33_000), frames: [0] },
			{ start: key(33_000), end: undefined, frames: [33_000] },
			// Stamped at the first start past the marker, on the wire too.
			{ start: key(at), end: undefined, frames: [at] },
		]);
	}
});

test("Legacy Producer moves a picture with the parameter sets a marker moved", async () => {
	const media = track(Time.Timescale.MICRO);
	const subscriber = media.subscribe({ ranges: [{ order: "ascending" }] });
	const producer = new Producer(media, new Format("video"));
	producer.encode(new Uint8Array([1]), Duration.micros(0), true);
	producer.discontinuity(Duration.micros(33_000));
	// The parameter sets, then their picture, both at the marker.
	producer.encode(new Uint8Array([1]), Duration.micros(33_000), true);
	producer.encode(new Uint8Array([1]), Duration.micros(33_000), true);
	producer.encode(new Uint8Array([1]), Duration.micros(66_000), false);
	producer.finish();

	// Its End follows the source's 33ms cadence past the last frame, not the moved start's.
	expect((await groups(subscriber))[2]).toEqual({
		start: 33_001n,
		end: 99_000n,
		frames: [33_001, 33_001, 66_000],
	});
});

test("Legacy Producer reorders a group whose frame is written below its moved keyframe", async () => {
	const media = track(Time.Timescale.MILLI);
	const subscriber = media.subscribe({ ranges: [{ order: "ascending" }] });
	const producer = new Producer(media, new Format("video"));
	producer.encode(new Uint8Array([1]), Duration.micros(0), true);
	producer.discontinuity(Duration.micros(33_000));
	// Moved to the next millisecond past the marker, while the frame after it stays below.
	producer.encode(new Uint8Array([1]), Duration.micros(33_000), true);
	producer.encode(new Uint8Array([1]), Duration.micros(33_500), false);
	producer.finish();

	// Its presentation end no longer bounds its decode-order tail, so no end marker says so.
	expect((await groups(subscriber))[2]).toEqual({ start: 34n, end: undefined, frames: [34_000, 33_500] });
});

test("Legacy Producer refuses an end below a frame of the open group, for every kind", () => {
	for (const kind of ["audio", "video", "data"] as const) {
		const media = track(Time.Timescale.MICRO);
		const producer = new Producer(media, new Format(kind));
		producer.encode(new Uint8Array([1]), Duration.micros(0), true);
		producer.encode(new Uint8Array([1]), Duration.micros(40_000), false);
		// Reordered: the newest frame presents before the last one decoded.
		producer.encode(new Uint8Array([1]), Duration.micros(20_000), false);
		expect(() => producer.discontinuity(Duration.micros(30_000))).toThrow();
		// Refused before anything changed: the group is still open and takes the next frame.
		producer.encode(new Uint8Array([1]), Duration.micros(60_000), false);
		producer.discontinuity(Duration.micros(80_000));
		producer.finish();
	}
});

test("Legacy Producer skips the keys below a non-microsecond track's first group", async () => {
	const media = track(Time.Timescale.MILLI);
	const producer = new Producer(media, new Format("video"));
	producer.encode(new Uint8Array([1]), Duration.micros(5_500), true);
	// A group at a skipped key is refused, so the skip covered every millisecond below 5.
	expect(() => media.appendGroup({ payload: new Uint8Array(), timestamp: Time.Timestamp.fromMillis(4) })).toThrow();
	expect(media.largest()?.group).toBe(5n);
	producer.finish();
});

test("Legacy Producer refuses a scale-less track", () => {
	const media = new Track.Producer("legacy", { timescale: null });
	const producer = new Producer(media, new Format("video"));
	expect(() => producer.encode(new Uint8Array([1]), Duration.micros(0), true)).toThrow(NetError.TimestampMismatch);
});
