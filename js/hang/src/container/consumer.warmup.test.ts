import { expect, onTestFinished, spyOn, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { type Group, Time, Track } from "@moq/net";
import { hooks } from "../../../net/src/internal.ts";
import { within } from "../subscription.test-util.ts";
import { Consumer, type Delay, type Read, subscription } from "./consumer.ts";
import { encodeFrame, Format } from "./legacy.ts";

const BUDGET = 500;

// A consumer that starts `min` plus `warmup` behind the live edge and skips at `max`, `null` for no limit.
// With `owed`, the subscription reads from that group, which an unserved fill owes as a session's feed
// would, so the ordered read waits for it.
function setup(delay = BUDGET, warmup = 0, min = delay, max: number | null = delay, owed?: bigint) {
	const clock = new Manual();
	const installed = clock.install();
	// Drain the in-memory readers and their continuations without moving time.
	const flush = () => clock.advance(Duration.ZERO);
	const track = new Track.Producer("video", { timescale: Time.Timescale.MICRO, maxAge: null });
	if (owed !== undefined) track.requests();
	// A null max delay sets no subscriber limit; an omitted one is zero.
	const subscriber = track.subscribe(within(max === null ? null : Duration.millis(max + warmup)));
	if (owed !== undefined) subscriber.withRange({ start: { included: owed } });
	const consumer = new Consumer(subscriber, {
		format: new Format("video"),
		delay: { min: Duration.millis(min), max: max === null ? null : Duration.millis(max) },
		warmup: Duration.millis(warmup),
	});
	const results: Read[] = [];
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const reading = (async () => {
		for (;;) {
			const result = await consumer.next();
			if (!result) return;
			results.push(result);
		}
	})();
	onTestFinished(async () => {
		consumer.close();
		track.finish();
		track.close();
		try {
			await reading;
		} finally {
			warn.mockRestore();
			installed.close();
		}
	});
	return { clock, track, results, flush };
}

// Each frame as "<group>@<µs>".
function frames(results: Read[]): string[] {
	return results.flatMap((read) =>
		read.kind === "frame" ? [`${read.group}@${read.frame.timestamp.asMicros()}`] : [],
	);
}

function write(group: Group.Producer, timestamp: number) {
	group.writeFrame({
		payload: encodeFrame(new Uint8Array([1]), Duration.micros(timestamp)),
		timestamp: Time.Timestamp.fromMicros(timestamp),
	});
}

function group(track: Track.Producer, sequence: bigint, timestamps: number[]): Group.Producer {
	const group = hooks.createEmpty(track, sequence);
	for (const timestamp of timestamps) write(group, timestamp);
	return group;
}

// The ordered read decides the start: a group its feed owes below the live edge is waited for.
test("the start waits for an earlier group when the live edge arrives first", async () => {
	const { track, results, flush } = setup(BUDGET, 0, BUDGET, BUDGET, 4_999_999n);
	group(track, 5_000_000n, [5_000_000]);
	await flush();
	expect(frames(results)).toEqual([]);

	group(track, 4_999_999n, [4_999_999]).finish();
	await flush();
	expect(frames(results)).toEqual(["4999999@4999999", "5000000@5000000"]);
});

test("a zero reach starts at a live edge that arrives first", async () => {
	const { track, results, flush } = setup(0);
	group(track, 5n, [5_000_000]);
	await flush();
	expect(frames(results)).toEqual(["5@5000000"]);
});

test("the warmup reaches further back for the start", async () => {
	for (const [warmup, start] of [
		[0, "4@4800000"],
		[300, "3@4500000"],
	] as const) {
		const { track, results, flush } = setup(200, warmup);
		// Group 4 covers the max delay alone, but not the warmup too. The ordered read hands them out
		// in key order, so the start skip picks the start among them.
		group(track, 3n, [4_500_000]).finish();
		group(track, 4n, [4_800_000]).finish();
		group(track, 5n, [5_000_000]).finish();
		await flush();
		expect(frames(results)[0]).toEqual(start);
		results.length = 0;
	}
});

test("the start needs no wait once a group covers the reach", async () => {
	const { track, results, flush } = setup();
	group(track, 5n, [5_000_000, 5_000_000 + BUDGET * 1000]);
	await flush();
	expect(frames(results)).toEqual(["5@5000000", "5@5500000"]);
});

test("the start keeps a group that began before the reach but covers it", async () => {
	const { track, results, flush } = setup(200, 300);
	// Group 4 begins 600ms before the newest content, past the 500ms reach, yet covers its 4.5s target.
	group(track, 4n, [4_400_000, 4_600_000, 4_900_000]).finish();
	group(track, 5n, [5_000_000]);
	await flush();
	expect(frames(results)[0]).toEqual("4@4400000");
});

test("the age skip still drops a group its successor covers", async () => {
	const { track, results, flush } = setup();
	// Group 6 starts a whole budget behind group 7's content, so group 5 cannot cover the reach.
	group(track, 5n, [5_000_000]);
	group(track, 6n, [5_000_000 + (BUDGET + 100) * 1000]).finish();
	group(track, 7n, [5_000_000 + (2 * BUDGET + 200) * 1000]);
	await flush();
	expect(frames(results)[0]).toEqual("6@5600000");
});

test("a large max delay alone starts at a live edge that arrives first", async () => {
	const { track, results, flush } = setup(0, 0, 0, 10_000);
	group(track, 5n, [5_000_000]);
	await flush();
	expect(frames(results)).toEqual(["5@5000000"]);
});

test("an unlimited max delay still reaches the min delay", async () => {
	const { track, results, flush } = setup(BUDGET, 0, BUDGET, null, 4n);
	group(track, 5n, [5_000_000]);
	await flush();
	expect(frames(results)).toEqual([]);

	group(track, 4n, [4_500_000]).finish();
	await flush();
	expect(frames(results)).toEqual(["4@4500000", "5@5000000"]);
});

test("the covering group is kept while its warmup arrives, and read once all of it is here", async () => {
	const { track, results, flush } = setup(200, 300);
	// Group 4 covers the 4.5s target, and was superseded before anything of it was read.
	const covering = group(track, 4n, [4_400_000]);
	group(track, 5n, [5_000_000]);
	await flush();
	expect(frames(results)).toEqual([]);

	for (const timestamp of [4_420_000, 4_700_000, 4_900_000]) {
		write(covering, timestamp);
		await flush();
	}
	covering.finish();
	await flush();
	expect(frames(results)).toEqual(["4@4400000", "4@4420000", "4@4700000", "4@4900000", "5@5000000"]);
});

test("the covering group is kept while it arrives after the first read, without a warmup", async () => {
	const { track, results, flush } = setup(200);
	// Group 4 covers the 4.8s target, so its media before that point is older than the max delay.
	const covering = group(track, 4n, [4_400_000]);
	await flush();
	expect(frames(results)).toEqual(["4@4400000"]);
	group(track, 5n, [5_000_000]);
	await flush();

	for (const timestamp of [4_433_000, 4_700_000, 4_900_000]) {
		write(covering, timestamp);
		await flush();
	}
	covering.finish();
	await flush();
	expect(frames(results)).toEqual(["4@4400000", "4@4433000", "4@4700000", "4@4900000", "5@5000000"]);
});

test("a join starts at the group covering its min delay, whatever its subscription reaches", async () => {
	for (const [min, first, max] of [
		[0, 900, 600],
		[50, 800, 600],
		[150, 700, 600],
		[400, 500, 600],
		[0, 900, null],
		[150, 700, null],
	] as const) {
		const clock = new Manual();
		const installed = clock.install();
		const track = new Track.Producer("video", { timescale: Time.Timescale.MICRO, maxAge: null });
		for (let i = 0; i < 10; i++) group(track, BigInt(i * 100_000), [i * 100_000]).finish();
		const delay = { min: Duration.millis(min), max: max === null ? null : Duration.millis(max) };
		const consumer = new Consumer(track.subscribe(subscription(delay)), { format: new Format("video"), delay });
		await clock.advance(Duration.ZERO);
		// The edge is where the reader joined, not where it first reads.
		group(track, 1_000_000n, [1_000_000]).finish();
		const read = consumer.next();
		await clock.advance(Duration.ZERO);
		expect(frames([(await read) as Read])).toEqual([`${first * 1000}@${first * 1000}`]);
		consumer.close();
		track.finish();
		track.close();
		installed.close();
	}
});

test("a subscription states no min delay", () => {
	const ms = Duration.millis;
	const start = (delay: Delay) => subscription(delay).ranges?.[0].start;
	expect(start({ max: ms(500) })).toEqual({ live: { min: null, max: ms(500) } });
	expect(start({ min: ms(200), max: ms(500) })).toEqual({ live: { min: null, max: ms(500) } });
	expect(start({ min: ms(200), max: null })).toEqual({ live: { min: null, max: null } });
	// A zero max is a join at the latest group, and no bound at all is history.
	expect(start({})).toEqual({ live: { min: Duration.ZERO, max: Duration.ZERO } });
	expect(start({ max: null })).toBeUndefined();
});
