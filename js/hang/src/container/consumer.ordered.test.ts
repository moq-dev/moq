// A consumer reading an ordered reader: the reader decides every hole, and the arrival subscription
// only feeds the estimate.
import { expect, onTestFinished, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { type Group, Time, Track } from "@moq/net";
import { Signal } from "@moq/signals";
import { fixture } from "../../../net/src/fixture.test-util.ts";
import { hooks } from "../../../net/src/internal.ts";
import { u53 } from "../catalog/integers.ts";
import { within } from "../subscription.test-util.ts";
import { Consumer, type Read, subscription } from "./consumer.ts";
import { encodeFrame, Format } from "./legacy.ts";

const flush = () => new Promise<void>((resolve) => setImmediate(resolve));

// One 20 ms CELT packet: its TOC byte states the duration, which an Opus format reads.
const OPUS = new Uint8Array([0xf8]);

// An audio track whose missing groups an unserved fill owes, as a session's feed would, read by a
// consumer whose ordered reader waits `wait` for a hole and whose arrival subscription reaches 2 s.
// Frames state no duration unless `opus`.
function setup(wait: number, opus = false) {
	const { scope, clock } = fixture();
	const track = new Track.Producer("audio", { timescale: Time.Timescale.MICRO, maxAge: null });
	const requests = track.requests();
	const ordered = track.subscribe(subscription({ min: Duration.ZERO, max: Duration.millis(wait) })).ordered();
	const consumer = new Consumer(track.subscribe(within(Duration.secs(2))), {
		format: opus
			? new Format({
					codec: "opus",
					sampleRate: u53(48_000),
					numberOfChannels: u53(2),
					container: { kind: "legacy" },
				})
			: new Format("audio"),
		delay: { max: Duration.secs(2) },
		ordered,
	});
	scope.defer(() => {
		consumer.close();
		requests.close();
		track.close();
	});
	const reads: Read[] = [];
	const reading = (async () => {
		for (;;) {
			const read = await consumer.next();
			if (!read) return;
			reads.push(read);
		}
	})();
	// One finished group holding a 20 ms frame at `ms`.
	const write = (sequence: bigint, ms: number) => {
		const group = hooks.createEmpty(track, sequence);
		group.writeFrame({
			payload: encodeFrame(opus ? OPUS : new Uint8Array([1]), Duration.millis(ms)),
			timestamp: Time.Timestamp.fromMillis(ms),
		});
		group.finish();
	};
	return {
		clock,
		track,
		consumer,
		reads,
		write,
		// What was read, as `frame 20` or `gap 20+20`, in ms.
		read: () =>
			reads.map((read) =>
				read.kind === "gap"
					? `gap ${read.timestamp.asMillis()}+${read.duration.asMillis()}`
					: read.kind === "frame"
						? `frame ${read.frame.timestamp.asMillis()}`
						: `end ${read.end.asMillis()}`,
			),
		async close() {
			consumer.close();
			requests.close();
			track.finish();
			track.close();
			try {
				await reading;
			} finally {
				clock[Symbol.dispose]();
			}
		},
	};
}

test("a hole is waited for as long as the ordered reader waits, then read as a gap", async () => {
	const t = setup(100);
	try {
		t.write(0n, 0);
		t.write(2n, 40);
		await flush();
		expect(t.read()).toEqual(["frame 0"]);
		// The consumer keeps no wait of its own: the reader's budget alone holds the group past the hole.
		await t.clock.advance(Duration.millis(99));
		expect(t.read()).toEqual(["frame 0"]);
		await t.clock.advance(Duration.millis(1));
		await flush();
		expect(t.read()).toEqual(["frame 0", "gap 0+40", "frame 40"]);
	} finally {
		await t.close();
	}
});

test("a gap the reader reports before an empty group still reads as a gap before the next frame", async () => {
	const t = setup(100);
	try {
		t.write(0n, 0);
		// Group 2 holds nothing. The hole at 1 ages from group 2's arrival, while group 2 ages from
		// group 3's later one, so the reader hands out the empty group 2 with the gap on it.
		hooks.createEmpty(t.track, 2n).finish();
		await t.clock.advance(Duration.millis(90));
		t.write(3n, 60);
		await t.clock.advance(Duration.millis(10));
		await flush();
		expect(t.read()).toEqual(["frame 0", "gap 0+60", "frame 60"]);
	} finally {
		await t.close();
	}
});

test("a group that lands within the reader's wait fills its hole", async () => {
	const t = setup(100);
	try {
		t.write(0n, 0);
		t.write(2n, 40);
		await t.clock.advance(Duration.millis(50));
		t.write(1n, 20);
		await flush();
		expect(t.read()).toEqual(["frame 0", "frame 20", "frame 40"]);
	} finally {
		await t.close();
	}
});

test.each(["observer", "consumer"])("closing the %s releases a stalled observed group", async (which) => {
	onTestFinished(new Manual().install().close);
	const track = new Track.Producer("audio", { timescale: Time.Timescale.MICRO, maxAge: null });
	const sub = track.subscribe(within(Duration.secs(2)));
	const observer = new Signal<Track.Subscriber | undefined>(sub);
	const recv = sub.recvGroup.bind(sub);
	let observed: Group.Consumer | undefined;
	sub.recvGroup = async () => {
		const group = await recv();
		observed = group;
		return group;
	};
	const consumer = new Consumer(track.subscribe(), { format: new Format("audio"), observer });
	const group = hooks.createEmpty(track, 0n);
	try {
		await flush();
		expect(observed).toBeDefined();
		expect(observed?.closed.peek()).toBeUndefined();
		if (which === "observer") observer.set(undefined);
		else consumer.close();
		await flush();
		expect(observed?.closed.peek()).toBeNull();
		expect(sub.closed.peek()).toBeUndefined();
	} finally {
		consumer.close();
		sub.close();
		group.finish();
		track.close();
	}
});

test("the estimate observes late groups the ordered reader gave up on", async () => {
	// The spread after 5 s of groups 20 ms apart, every tenth landing `late` ms past its turn.
	const spread = async (late: number) => {
		const t = setup(50);
		try {
			const arrivals = Array.from({ length: 250 }, (_, i) => ({ i, at: i * 20 + (i % 10 === 5 ? late : 0) }));
			arrivals.sort((a, b) => a.at - b.at);
			let at = 0;
			for (const arrival of arrivals) {
				await t.clock.advance(Duration.millis(arrival.at - at));
				at = arrival.at;
				t.write(BigInt(arrival.i), arrival.i * 20);
			}
			await flush();
			// The reader passed each late group long before it landed, so it plays as a gap.
			if (late > 0) expect(t.read()).not.toContain("frame 100");
			return t.consumer.spread.peek();
		} finally {
			await t.close();
		}
	};
	expect((await spread(300)).gt(await spread(0))).toBe(true);
});

test("a gap over keys that held no media is no loss", async () => {
	const t = setup(100, true);
	try {
		// Keyed by timestamp in microseconds, with the keys between never declared skipped. The group
		// past them opens before its frame lands, and the reader gives the keys up while it waits.
		t.write(0n, 0);
		const group = hooks.createEmpty(t.track, 20_000n);
		await t.clock.advance(Duration.millis(100));
		// A later group the reader hands out at once wakes the consumer before the frame says nothing
		// was missing.
		hooks.skipTrackGroups(t.track, 20_001n, 40_000n);
		t.write(40_000n, 40);
		await flush();
		group.writeFrame({ payload: encodeFrame(OPUS, Duration.millis(20)), timestamp: Time.Timestamp.fromMillis(20) });
		group.finish();
		await flush();
		expect(t.read()).toEqual(["frame 0", "frame 20", "frame 40"]);
	} finally {
		await t.close();
	}
});

test("a gap over keys that held media is still a loss", async () => {
	const t = setup(100, true);
	try {
		t.write(0n, 0);
		t.write(40_000n, 40);
		await t.clock.advance(Duration.millis(100));
		await flush();
		expect(t.read()).toEqual(["frame 0", "gap 20+20", "frame 40"]);
	} finally {
		await t.close();
	}
});

test("an open group that never delivers a frame is passed once the reader's wait ages it", async () => {
	const t = setup(100, true);
	try {
		t.write(0n, 0);
		// Opened, never written or finished.
		hooks.createEmpty(t.track, 1n);
		// Group 2 lands at 20 ms. The reader expires the open group a wait after its successor landed.
		for (let i = 2; i <= 6; i++) {
			await t.clock.advance(Duration.millis(20));
			t.write(BigInt(i), i * 20);
		}
		await t.clock.advance(Duration.millis(19));
		await flush();
		expect(t.read()).toEqual(["frame 0"]);
		await t.clock.advance(Duration.millis(1));
		await flush();
		expect(t.read()).toEqual([
			"frame 0",
			"gap 20+20",
			"frame 40",
			"frame 60",
			"frame 80",
			"frame 100",
			"frame 120",
		]);
	} finally {
		await t.close();
	}
});

// Keys the ordered reader gave up on below an open GOP lose nothing when its leading pictures continue
// the timeline, so the keyframe waits for them rather than read behind a gap.
test("an open GOP past keys the reader gave up on waits for its leading picture", async () => {
	const { scope, clock } = fixture();
	const track = new Track.Producer("video", { timescale: Time.Timescale.MICRO, maxAge: null });
	const requests = track.requests();
	const ordered = track.subscribe(subscription({ min: Duration.ZERO, max: Duration.millis(100) })).ordered();
	const consumer = new Consumer(track.subscribe(within(Duration.secs(2))), {
		format: new Format("video"),
		delay: { min: Duration.ZERO, max: Duration.secs(2) },
		ordered,
	});
	scope.defer(() => {
		consumer.close();
		requests.close();
		track.close();
	});
	const reads: string[] = [];
	const reading = (async () => {
		for (;;) {
			const read = await consumer.next();
			if (!read) return;
			reads.push(read.kind === "frame" ? `frame ${read.frame.timestamp.asMillis()}` : read.kind);
		}
	})();
	// A group's transport times never decrease, so a reordered picture rides at the newest one so
	// far, `at`; its payload keeps its own presentation time.
	const frame = (group: ReturnType<typeof track.appendGroup>, ms: number, at = ms) =>
		group.writeFrame({
			payload: encodeFrame(new Uint8Array([1]), Duration.millis(ms)),
			timestamp: Time.Timestamp.fromMillis(at),
		});
	try {
		const first = hooks.createEmpty(track, 0n);
		for (const [ms, at] of [
			[0, 0],
			[120, 120],
			[40, 120],
			[80, 120],
		])
			frame(first, ms, at);
		first.finish();
		await flush();
		// The keys between never land, so the reader gives them up once the budget passes.
		const open = hooks.createEmpty(track, 280_000n);
		frame(open, 280);
		await clock.advance(Duration.millis(100));
		await flush();
		expect(reads).toEqual(["frame 0", "frame 120", "frame 40", "frame 80"]);
		frame(open, 160, 280);
		open.finish();
		await clock.advance(Duration.ZERO);
		await flush();
		expect(reads).toEqual(["frame 0", "frame 120", "frame 40", "frame 80", "frame 280", "frame 160"]);
	} finally {
		consumer.close();
		requests.close();
		track.finish();
		track.close();
		await reading;
		clock[Symbol.dispose]();
	}
});
