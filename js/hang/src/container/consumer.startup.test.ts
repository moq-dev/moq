import { expect, onTestFinished, spyOn, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { type Group, Errors as NetError, StreamCode, Time, Track } from "@moq/net";
import { hooks } from "../../../net/src/internal.ts";
import { within } from "../subscription.test-util.ts";
import { Consumer, type Delay, type Read, subscription } from "./consumer.ts";
import { encodeFrame, Format } from "./legacy.ts";

// A consumer at `maxDelay` on a local track, which owes no missing group until a fill handler opens.
function setup(max: number | Delay = 100) {
	const delay = typeof max === "number" ? { min: null, max: Duration.millis(max) } : max;
	const asked = typeof max === "number" ? within(Duration.millis(max)) : subscription(max);
	const clock = new Manual();
	const installed = clock.install();
	// Drain the in-memory readers and their continuations without moving time.
	const flush = () => clock.advance(Duration.ZERO);
	const track = new Track.Producer("video", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(track.subscribe(asked), { format: new Format("video"), delay });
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
	return { track, consumer, results, warn, flush };
}

// Each item as "gap <µs>+<µs>", "<group>@<µs>" for a frame, or "end <group>@<µs>".
function items(results: Read[]): string[] {
	return results.map((read) => {
		if (read.kind === "gap") return `gap ${read.timestamp.asMicros()}+${read.duration.asMicros()}`;
		if (read.kind === "end") return `end ${read.group}@${read.end.asMicros()}`;
		return `${read.group}@${read.frame.timestamp.asMicros()}`;
	});
}

function frames(results: Read[]) {
	return results.flatMap((read) => (read.kind === "frame" ? [read] : []));
}

// Stamped by the group's key rather than its media time, so a marker or a bridge sharing its
// predecessor's media time still starts past it, as a group's first frame has to.
function write(group: Group.Producer, timestamp: number, marker = false) {
	group.writeFrame({
		payload: encodeFrame(marker ? new Uint8Array() : new Uint8Array([1]), Duration.micros(timestamp)),
		timestamp: Time.Timestamp.fromMicros(Number(group.start)),
	});
}

for (const emptySuccessor of [false, true]) {
	test.each([0, 100])(
		`Consumer starts across a hole after an empty reset (empty successor: ${emptySuccessor}, maxDelay: %s)`,
		async (maxDelay) => {
			const { track, results, warn, flush } = setup(maxDelay);
			const stale = hooks.createEmpty(track, 16n);
			await flush();
			if (emptySuccessor) {
				const empty = hooks.createEmpty(track, 17n);
				empty.finish();
				await flush();
			}
			hooks.abortGroup(stale, new NetError.Stream(StreamCode.Old));
			await flush();
			expect(results).toEqual([]);

			const sequence = emptySuccessor ? 19n : 18n;
			const live = hooks.createEmpty(track, sequence);
			for (let i = 0; i < 5; i++) write(live, 1_000_000 + i * 33_333);
			await flush();

			// Nothing was read before the live group, so the stale one leaves no gap.
			expect(items(results)).toEqual([
				...[1_000_000, 1_033_333, 1_066_666, 1_099_999, 1_133_332].map(
					(timestamp) => `${sequence}@${timestamp}`,
				),
			]);
			expect(frames(results).map((read) => read.frame.keyframe)).toEqual([true, false, false, false, false]);
			expect(warn).not.toHaveBeenCalled();
		},
	);
}

test("Consumer preserves a declared marker before its first media across a hole", async () => {
	const { track, results, warn, flush } = setup();
	const marker = hooks.createEmpty(track, 16n);
	write(marker, 0, true);
	marker.finish();
	await flush();
	expect(items(results)).toEqual(["end 16@0"]);

	const live = hooks.createEmpty(track, 18n);
	write(live, 50_000);
	await flush();
	// Group 17 never arrived, so the media after the marker is past a gap. It spans the declared
	// pause too: the reader can't tell where group 17 would have started.
	expect(items(results)).toEqual(["end 16@0", "gap 0+50000", "18@50000"]);
	expect(frames(results)[0].frame.keyframe).toBe(true);
	expect(warn).not.toHaveBeenCalled();
});

test.each([false, true])("Consumer still waits for a gap after media (playhead reset: %p)", async (reset) => {
	const { track, consumer, results, warn, flush } = setup(1000);
	const first = hooks.createEmpty(track, 16n);
	write(first, 0);
	first.finish();
	await flush();
	expect(items(results)).toEqual(["16@0"]);
	// From here its missing groups an unserved fill owes, as a session's feed would, so the ordered
	// read waits out the max delay for each hole.
	track.requests();

	if (reset) {
		const marker = hooks.createEmpty(track, 17n);
		write(marker, 0, true);
		marker.finish();
		await flush();
		expect(items(results)).toEqual(["16@0", "end 17@0"]);
	}
	const sequence = reset ? 20n : 19n;
	const later = hooks.createEmpty(track, sequence);
	write(later, 50_000);
	await flush();
	// The ordered read holds the group past the hole until the hole resolves, so none of it is buffered.
	expect(consumer.buffered.peek()).toEqual([]);
	expect(frames(results)).toHaveLength(1);

	// Supply the missing, timestamp-contiguous bridge and prove the queued frame survives. The key
	// below it was never produced, as an appending publisher declares.
	hooks.skipTrackGroups(track, sequence - 2n, sequence - 1n);
	const bridge = hooks.createEmpty(track, sequence - 1n);
	write(bridge, 0);
	bridge.finish();
	await flush();
	// The bridge closes the hole, so nothing reads as a gap.
	expect(items(results)).toEqual(["16@0", ...(reset ? ["end 17@0"] : []), `${sequence - 1n}@0`, `${sequence}@50000`]);
	expect(warn).not.toHaveBeenCalled();
});

// A group superseded before anything of it was read may expire on its way, so it is held until all of it
// is here, whether its successor is held or only named as the largest. Pairs Rust's
// `a_superseded_first_group_is_read_whole_or_not_at_all`.
for (const held of [true, false]) {
	for (const evicted of [true, false]) {
		test(`a superseded first group is read whole or not at all (successor held: ${held}, evicted: ${evicted})`, async () => {
			const { track, results, warn, flush } = setup(500);
			const requests = track.requests();
			const first = hooks.createEmpty(track, 0n);
			write(first, 0);
			const next = hooks.createEmpty(track, 200_000n);
			write(next, 200_000);
			next.finish();
			// The hole between them keeps the successor from the reader until it is settled.
			const settle = () => requests.skipGroups(1n, 200_000n);
			if (held) settle();
			await flush();
			expect(items(results)).toEqual([]);

			if (evicted) hooks.abortGroup(first, new NetError.Stream(StreamCode.Old));
			else first.finish();
			if (!held) settle();
			await flush();
			expect(items(results)).toEqual([...(evicted ? [] : ["0@0"]), "200000@200000"]);
			expect(warn).not.toHaveBeenCalled();
		});
	}
}

// Pairs Rust's `a_stated_min_waits_for_its_covering_group`.
for (const max of [Duration.secs(10), null]) {
	test(`a group older than the min waits for the one covering it (max: ${max?.asMillis()})`, async () => {
		const { track, results, flush } = setup({ min: Duration.millis(150), max });
		const requests = track.requests();
		for (const at of [0, 500_000, 700_000]) {
			const group = hooks.createEmpty(track, BigInt(at));
			write(group, at);
			group.finish();
		}
		await flush();
		expect(items(results)).toEqual([]);
		requests.skipGroups(1n, 500_000n);
		requests.skipGroups(500_001n, 700_000n);
		await flush();
		expect(items(results)).toEqual(["500000@500000", "700000@700000"]);
	});
}

test("a first group nothing superseded is read at once", async () => {
	const { track, results, flush } = setup(500);
	write(hooks.createEmpty(track, 0n), 0);
	await flush();
	expect(items(results)).toEqual(["0@0"]);
});

test("the reader's place settles once it reads past the live edge it joined at", async () => {
	const { track, consumer, flush } = setup(500);
	const joined = hooks.createEmpty(track, 0n);
	expect(consumer.place.peek()).toBeUndefined();
	write(joined, 0);
	await flush();
	expect(consumer.place.peek()).toEqual({ group: 0n, settled: false });
	joined.finish();
	write(hooks.createEmpty(track, 100_000n), 100_000);
	await flush();
	expect(consumer.place.peek()).toEqual({ group: 0n, settled: true });
});
