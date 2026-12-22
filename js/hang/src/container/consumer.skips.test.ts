import { afterEach, beforeEach, expect, spyOn, test } from "bun:test";
import { Duration, type Installed } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Time, Track, Varint } from "@moq/net";
import { Signal } from "@moq/signals";
import { hooks } from "../../../net/src/internal.ts";
import { Consumer, type Delay } from "./consumer.ts";
import { Format } from "./legacy.ts";

let installed: Installed;
beforeEach(() => {
	installed = new Manual().install();
});
afterEach(() => {
	installed.close();
});

const flush = () => new Promise<void>((resolve) => setImmediate(resolve));

for (const count of [1, 16, 256]) {
	test(`Consumer summarizes ${count} skipped groups once per catch-up`, async () => {
		const warn = spyOn(console, "warn").mockImplementation(() => {});
		const track = hooks.pendingTrack("tone");
		const delay = new Signal<Delay>({ max: Duration.millis(30_000) });
		const consumer = new Consumer(track.subscribe({ ranges: [{}] }), {
			format: new Format("data"),
			delay,
		});
		const write = (sequence: bigint, timestamp: number) => {
			const group = hooks.createEmpty(track, sequence);
			group.writeFrame({ payload: Varint.encode(timestamp), timestamp: Time.Timestamp.now() });
			return group;
		};
		const buffered = async (timestamp: number) => {
			while (consumer.buffered.peek().at(-1)?.end.asMillis() !== timestamp) await consumer.buffered.changed();
		};
		try {
			// Sparse sequence numbers make the count differ from the sequence range.
			for (let i = 0; i < count; i++) write(BigInt(i) * 2n, i * 1000);
			await buffered(count - 1);
			expect(warn).not.toHaveBeenCalled();
			delay.set({ max: Duration.ZERO });
			const newest = write(BigInt(count) * 2n, count * 1000);
			await buffered(count);
			expect(warn).toHaveBeenCalledTimes(1);
			expect(warn).toHaveBeenLastCalledWith(`skipping slow groups: track=tone 0 -> ${count * 2} count=${count}`);
			expect(consumer.buffered.peek()[0]?.start).toEqual(Duration.millis(count));
			// The retained group is still delivered, and another catch-up reports separately.
			expect(await consumer.next()).toMatchObject({ kind: "frame", group: BigInt(count) * 2n });
			newest.writeFrame({ payload: Varint.encode(count * 1000), timestamp: Time.Timestamp.now() });
			write(BigInt(count) * 2n + 2n, (count + 1) * 1000);
			await buffered(count + 1);
			expect(warn).toHaveBeenCalledTimes(2);
			expect(warn).toHaveBeenLastCalledWith(
				`skipping slow groups: track=tone ${count * 2} -> ${count * 2 + 2} count=1`,
			);
		} finally {
			consumer.close();
			track.finish();
			track.close();
			warn.mockRestore();
		}
	});
}

// Pairs `rs/moq-mux`'s `a_buffered_backlog_starts_within_the_budget`: a backlog that lands whole before
// the first read starts at the first group whose first frame is within the budget of the newest one.
// Five one-second groups of ten frames and a one-frame sixth at 5 s, with a 1.5 s budget, start at the
// 4 s group, whether the sixth is open or finished.
for (const open of [true, false]) {
	test(`a buffered backlog starts within the budget (sixth group ${open ? "open" : "finished"})`, async () => {
		const warn = spyOn(console, "warn").mockImplementation(() => {});
		const track = hooks.pendingTrack("backlog");
		const consumer = new Consumer(track.subscribe({ ranges: [{}] }), {
			format: new Format("data"),
			delay: { max: Duration.millis(1500) },
		});
		const frame = (micros: number) => ({ payload: Varint.encode(micros), timestamp: Time.Timestamp.now() });
		try {
			for (let g = 0n; g < 5n; g++) {
				const group = hooks.createEmpty(track, g);
				for (let f = 0; f < 10; f++) group.writeFrame(frame(Number(g) * 1_000_000 + f * 100_000));
				group.finish();
			}
			const last = hooks.createEmpty(track, 5n);
			last.writeFrame(frame(5_000_000));
			if (!open) last.finish();
			while (consumer.buffered.peek().at(-1)?.end.asMillis() !== 5000) await consumer.buffered.changed();

			const read: number[] = [];
			for (let i = 0; i < 11; i++) {
				const next = await consumer.next();
				if (next?.kind !== "frame") throw new Error(`unexpected read: ${JSON.stringify(next)}`);
				read.push(next.frame.timestamp.asMicros());
			}
			const expected = [...Array.from({ length: 10 }, (_, f) => 4_000_000 + f * 100_000), 5_000_000];
			expect(read).toEqual(expected);
		} finally {
			consumer.close();
			track.finish();
			track.close();
			warn.mockRestore();
		}
	});
}

// The start waits on the next group's first frame, which may land within the budget, rather than
// dropping that group. Here the fifth group (4 s) arrived with its frames still in flight, so the start
// keeps the fourth and plays on into the fifth. Rust's
// `a_backlog_start_waits_on_a_successor_without_frames` pairs this case.
test("a backlog start waits on a successor without frames", async () => {
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const track = new Track.Producer("backlog", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(track.subscribe({ ranges: [{}] }), {
		format: new Format("data"),
		delay: { max: Duration.millis(1500) },
	});
	const frame = (micros: number) => ({
		payload: Varint.encode(micros),
		timestamp: Time.Timestamp.fromMicros(micros),
	});
	const frames = (g: bigint) => Array.from({ length: 10 }, (_, f) => Number(g) * 1_000_000 + f * 100_000);
	const read: number[] = [];
	const readN = async (n: number) => {
		for (let i = 0; i < n; i++) {
			const next = await consumer.next();
			if (next?.kind !== "frame") throw new Error(`unexpected read: ${JSON.stringify(next)}`);
			read.push(next.frame.timestamp.asMicros());
		}
	};
	try {
		for (let g = 0n; g < 4n; g++) {
			const group = hooks.createEmpty(track, g);
			for (const micros of frames(g)) group.writeFrame(frame(micros));
			group.finish();
		}
		const fifth = hooks.createEmpty(track, 4n);
		// The fifth group's frames left before the sixth's, though they land after it.
		const last = hooks.createEmpty(track, 5n);
		last.writeFrame(frame(5_000_000));
		last.finish();
		while (consumer.buffered.peek().at(-1)?.end.asMillis() !== 5000) await consumer.buffered.changed();

		await readN(10);
		for (const micros of frames(4n)) fifth.writeFrame(frame(micros));
		fifth.finish();
		await readN(11);
		expect(read).toEqual([...frames(3n), ...frames(4n), 5_000_000]);
	} finally {
		consumer.close();
		track.finish();
		track.close();
		warn.mockRestore();
	}
});

test("Consumer measures each skip's span over every group left, not just the new oldest", async () => {
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const track = new Track.Producer("tone", { timescale: Time.Timescale.MICRO, maxAge: null });
	const delay = new Signal<Delay>({ max: Duration.millis(30_000) });
	const consumer = new Consumer(track.subscribe({ ranges: [{}] }), {
		format: new Format("data"),
		delay,
	});
	const write = (sequence: bigint, timestamp: number) => {
		const group = hooks.createEmpty(track, sequence);
		group.writeFrame({ payload: Varint.encode(timestamp), timestamp: Time.Timestamp.fromMicros(Number(sequence)) });
	};
	const buffered = async (timestamp: number) => {
		while (consumer.buffered.peek().at(-1)?.end.asMillis() !== timestamp) await consumer.buffered.changed();
	};
	try {
		// Group 2 starts below group 1, so the span after skipping group 0 still reaches back to it.
		for (const [sequence, timestamp] of [
			[0n, 0],
			[1n, 10_000],
			[2n, 1_000],
			[3n, 12_000],
		] as const)
			write(sequence, timestamp);
		await buffered(12);
		// Before the first read, the span alone ages a group out: once reading began, its successor's
		// start bounds it instead, which the span always reaches past.
		delay.set({ max: Duration.millis(5) });
		write(4n, 13_000);
		await buffered(13);
		expect(warn).toHaveBeenLastCalledWith("skipping slow groups: track=tone 0 -> 3 count=3");
		expect(consumer.buffered.peek()).toEqual([
			{ start: Duration.millis(12), end: Duration.millis(12) },
			{ start: Duration.millis(13), end: Duration.millis(13) },
		]);
		// Joining mid-track is not a gap: nothing was read before it.
		expect(await consumer.next()).toMatchObject({ kind: "frame", group: 3n });
	} finally {
		consumer.close();
		track.finish();
		track.close();
		warn.mockRestore();
	}
});

// An open group blocks until its successor starts a whole budget behind the newest content, not until
// its own first frame does: the skip moves the cursor past the groups still in flight between, which
// a group arriving below the cursor never delivers.
test("a blocking group is kept until its successor starts a budget behind the newest", async () => {
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const track = new Track.Producer("tone", { timescale: Time.Timescale.MICRO, maxAge: null });
	// An unserved fill owes the groups in flight, as a session's feed would.
	track.requests();
	const consumer = new Consumer(track.subscribe({ ranges: [{}] }), {
		format: new Format("data"),
		delay: { min: null, max: Duration.millis(150) },
	});
	const write = (sequence: bigint, timestamp: number) => {
		const group = hooks.createEmpty(track, sequence);
		group.writeFrame({ payload: Varint.encode(timestamp), timestamp: Time.Timestamp.fromMicros(timestamp) });
		return group;
	};
	try {
		const blocking = write(0n, 0);
		expect(await consumer.next()).toMatchObject({ kind: "frame", group: 0n });
		// Group 3's stream wins the race, 160ms past group 0's first frame.
		write(3n, 160_000).finish();
		await flush();
		write(1n, 100_000).finish();
		write(2n, 130_000).finish();
		blocking.finish();
		const reads = [await consumer.next(), await consumer.next(), await consumer.next()];
		expect(reads).toMatchObject([
			{ kind: "frame", group: 1n },
			{ kind: "frame", group: 2n },
			{ kind: "frame", group: 3n },
		]);
		expect(warn).not.toHaveBeenCalled();
	} finally {
		consumer.close();
		track.finish();
		track.close();
		warn.mockRestore();
	}
});

// A group with no frame says nothing about the timeline, so the age bound is the first stamped group
// past the head, and the unstamped one between ages out with it.
test("a blocking group ages out past an unstamped successor", async () => {
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const track = new Track.Producer("tone", { timescale: Time.Timescale.MICRO, maxAge: null });
	const consumer = new Consumer(track.subscribe({ ranges: [{}] }), {
		format: new Format("data"),
		delay: { max: Duration.millis(150) },
	});
	try {
		const blocking = hooks.createEmpty(track, 0n);
		blocking.writeFrame({ payload: Varint.encode(0), timestamp: Time.Timestamp.fromMicros(0) });
		expect(await consumer.next()).toMatchObject({ kind: "frame", group: 0n });
		hooks.createEmpty(track, 1n).finish();
		const later = hooks.createEmpty(track, 2n);
		for (const timestamp of [1_000_000, 2_000_000])
			later.writeFrame({ payload: Varint.encode(timestamp), timestamp: Time.Timestamp.fromMicros(timestamp) });
		await flush();
		expect(await consumer.next()).toMatchObject({ kind: "gap" });
		expect(await consumer.next()).toMatchObject({ kind: "frame", group: 2n });
		blocking.finish();
	} finally {
		consumer.close();
		track.finish();
		track.close();
		warn.mockRestore();
	}
});

// The scenario of Rust's `a_late_tail_within_the_lag_plays_whole_and_one_late_past_the_max_is_given_up_at_it`,
// which gives up on the wall-clock bound, checked here on the media-time bound: a layer 400 ms behind with a max of its lag plus 100 ms, 100 ms frames, and the next group starting
// during an outage and landing first. A tail recovered within the lag plays whole, since the newest
// content is then less than the lag past where the next group starts. A tail lost past the max is
// given up once the newest content is the max past that start, no sooner; what of it landed late
// before then still plays, and what lands after never does.
test("a late tail within the lag plays whole, and one late past the max is given up at it", async () => {
	const warn = spyOn(console, "warn").mockImplementation(() => {});
	const open = () => {
		const track = new Track.Producer("video", { timescale: Time.Timescale.MICRO, maxAge: null });
		// An unserved fill owes the groups in flight, as a session's feed would.
		track.requests();
		const consumer = new Consumer(track.subscribe({ ranges: [{}] }), {
			format: new Format("data"),
			delay: { min: Duration.millis(400), max: Duration.millis(500) },
		});
		return { track, consumer };
	};
	const write = (group: ReturnType<typeof hooks.createEmpty>, ms: number) =>
		group.writeFrame({ payload: Varint.encode(ms * 1000), timestamp: Time.Timestamp.fromMicros(ms * 1000) });
	const label = (read: Awaited<ReturnType<Consumer["next"]>>) =>
		read?.kind === "frame" ? read.frame.timestamp.asMillis() : read?.kind;
	const range = (from: number, to: number) => Array.from({ length: (to - from) / 100 + 1 }, (_, i) => from + i * 100);
	// Group 0 up to `upto` ms, each frame read as it lands.
	const lead = async (track: Track.Producer, consumer: Consumer, upto: number) => {
		const group0 = hooks.createEmpty(track, 0n);
		for (const ms of range(0, upto)) {
			write(group0, ms);
			expect(label(await consumer.next())).toBe(ms);
		}
		return group0;
	};
	const settled = async (read: Promise<unknown>) => {
		let done = false;
		void read.then(() => {
			done = true;
		});
		await flush();
		return done;
	};

	try {
		// Recovered within the lag: group 1's first frames land before group 0's tail.
		{
			const { track, consumer } = open();
			try {
				const group0 = await lead(track, consumer, 800);
				const group1 = hooks.createEmpty(track, 1n);
				for (const ms of range(1000, 1200)) write(group1, ms);
				const next = consumer.next();
				expect(await settled(next)).toBe(false);
				write(group0, 900);
				group0.finish();
				const reads = [await next];
				for (let i = 0; i < 3; i++) reads.push(await consumer.next());
				expect(reads.map(label)).toEqual(range(900, 1200));
				group1.finish();
			} finally {
				consumer.close();
				track.finish();
				track.close();
			}
		}

		// Lost past the max: frame 800 lands late, at the lag, and plays; frame 900 lands only after
		// the newest content reached 1500 ms, the max past group 1's start, and never plays.
		{
			const { track, consumer } = open();
			try {
				const group0 = await lead(track, consumer, 700);
				const group1 = hooks.createEmpty(track, 1n);
				for (const ms of range(1000, 1200)) write(group1, ms);
				write(group0, 800);
				expect(label(await consumer.next())).toBe(800);
				for (const ms of [1300, 1400, 1499]) write(group1, ms);
				const next = consumer.next();
				expect(await settled(next)).toBe(false);
				write(group1, 1500);
				const reads = [await next];
				for (let i = 0; i < 7; i++) reads.push(await consumer.next());
				expect(reads.map(label)).toEqual(["gap", ...range(1000, 1400), 1499, 1500]);
				write(group0, 900);
				group0.finish();
				write(group1, 1600);
				expect(label(await consumer.next())).toBe(1600);
				group1.finish();
			} finally {
				consumer.close();
				track.finish();
				track.close();
			}
		}
	} finally {
		warn.mockRestore();
	}
});
