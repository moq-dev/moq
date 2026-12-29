import { expect, spyOn, test } from "bun:test";
import { Duration, Instant, now, Wall, yieldNow } from "@moq/clock";
import type { Manual } from "@moq/clock/test";
import { race } from "@moq/signals";
import * as fc from "fast-check";
import { DEFAULT_EXPIRY, Pool } from "./cache.ts";
import { useManualClock } from "./clock.test-util.ts";
import { defined } from "./defined.test-util.ts";
import { Delivered } from "./delivered.ts";
import { Runs } from "./drops.ts";
import {
	NotFound,
	ProtocolViolation,
	Skipped,
	StreamCode,
	StreamError,
	TimestampMismatch,
	TooFarBehind,
} from "./error.ts";
import type { FillGroups } from "./fill.ts";
import type { Consumer as GroupConsumer, Producer as GroupProducer } from "./group.ts";
import { Version as IetfVersion } from "./ietf/version.ts";
import { type DropRun, hooks, NO_MAX_DELAY, sameHole, skipHole, staleHole } from "./internal.ts";
import { GRACE, MAX_RUNS } from "./ledger.ts";
import { frameText, settlesWithin, textFrame } from "./mock.ts";
import { rescale, rescaleIn } from "./rescale.ts";
import { everyRange, LATEST as LATEST_RANGE, superseding, topPolicy, withMax } from "./subscription.test-util.ts";
import { Timescale, Timestamp } from "./time.ts";
import {
	authoredInfo,
	type Ordered,
	type Range,
	type Subscriber,
	Subscription,
	Producer as TrackProducer,
} from "./track.ts";
import { unwanted } from "./util/demand.ts";
import { Budget, rangesStart, union } from "./window.ts";

const enc = new TextEncoder();
const dec = new TextDecoder();

const CACHE_WINDOW_MS = DEFAULT_EXPIRY.asMillis();
// How late the pool's sweep may reclaim a group nothing writes to: it runs every half window.
const SWEEP_LAG_MS = CACHE_WINDOW_MS / 2;

test("a cached transport tail covers only positions it actually holds", async () => {
	const producer = new TrackProducer("test", {});
	const subscriber = producer.subscribe();
	const tail = hooks.receiveGroup(producer, { start: 0n, offset: 5 });
	tail.writeFrame({ payload: new Uint8Array([7]), timestamp: Timestamp.unscaled(tail.start) });
	tail.finish();
	expect(hooks.cachedGroup(subscriber, 0n)).toBeUndefined();
	const covered = hooks.cachedGroup(subscriber, 0n, 5);
	expect((await covered?.readFrameIndex())?.index).toBe(5);
	covered?.close();
	// Distinct hostile starts cannot create one cache copy per request.
	for (let start = 6; start < 106; start++)
		expect(() => hooks.receiveGroup(producer, { start: 0n, offset: start })).toThrow("duplicate group");
	const retained = hooks.cachedGroup(subscriber, 0n, 5);
	expect((await retained?.readFrameIndex())?.payload).toEqual(new Uint8Array([7]));
	retained?.close();
	subscriber.close();
	producer.finish();
	producer.close();
});

test("a reset group is continued only from a frame its copy still holds whole", async () => {
	const producer = new TrackProducer("test", { maxAge: null });
	const subscriber = producer.subscribe({ ranges: [] });
	const write = (key: bigint) => {
		const group = hooks.createEmpty(producer, key);
		for (let i = 0; i < 2; i++)
			group.writeFrame({ payload: new Uint8Array([i]), timestamp: Timestamp.unscaled(key) });
		return group;
	};
	const at = (key: bigint) => [0, 1, 2, 3].filter((index) => hooks.hasReset(subscriber, key, index));

	// Open, it is read as any other group.
	const cut = write(0n);
	expect(at(0n)).toEqual([]);
	// The frame the reset cut short is never handed out, nor anything past it.
	cut.createFrame({ size: 2, timestamp: Timestamp.unscaled(0n) }).write(new Uint8Array([2]));
	cut.abort();
	expect(at(0n)).toEqual([0, 1]);
	expect(hooks.resetGroup(subscriber, 0n, 2)).toBeUndefined();
	const reader = defined(hooks.resetGroup(subscriber, 0n, 1));
	expect(await reader.readFrameIndex()).toMatchObject({ index: 1, payload: new Uint8Array([1]) });
	// A partial group never reads as whole, however often it is asked.
	for (let i = 0; i < 2; i++) await expect(reader.readFrame()).rejects.toThrow("group aborted");
	expect(await reader.closed).toBeInstanceOf(Error);

	write(1n).skip();
	expect(at(1n)).toEqual([]);
	write(2n).finish();
	expect(at(2n)).toEqual([]);
	// Every other reader still refuses it.
	expect(hooks.cachedGroup(subscriber, 0n)).toBeUndefined();
	expect(hooks.holdsGroup(subscriber, 0n)).toBe(false);
	subscriber.close();
	producer.close();
});

test("a reset group whose copy shed its head is continued from what it still holds", async () => {
	hooks.limitTail(4);
	try {
		const producer = new TrackProducer("test", { maxAge: null });
		const subscriber = producer.subscribe({ ranges: [] });
		const group = hooks.createEmpty(producer, 0n);
		for (let i = 0; i < 8; i++)
			group.writeFrame({ payload: new Uint8Array([i, i]), timestamp: Timestamp.unscaled(0n) });
		const held = hooks.groupHeld(group);
		expect(held).toBeGreaterThan(0);
		group.abort();
		for (let index = 0; index < 9; index++) {
			const reader = hooks.resetGroup(subscriber, 0n, index);
			expect(reader !== undefined).toBe(index >= held && index < 8);
			if (!reader) continue;
			for (let at = index; at < 8; at++)
				expect(await reader.readFrameIndex()).toMatchObject({ index: at, payload: new Uint8Array([at, at]) });
			await expect(reader.readFrame()).rejects.toThrow("group aborted");
		}
		subscriber.close();
		producer.close();
	} finally {
		hooks.limitTail();
	}
});

const manual = useManualClock();

/** Let every pending microtask and timer callback run, so a parked read gets a turn. */
function settle(): Promise<void> {
	return yieldNow();
}

// A manual clock reading `initial` milliseconds. `set` moves it to an absolute time and fires
// what came due; `advanceTo` also drains what those timers schedule. Both take an absolute time,
// never a step, so a time behind the clock throws rather than silently leaving it in place.
function manualTime(initial: number) {
	const clock = manual();
	const installed = { close() {} };
	const to = (ms: number) => {
		const at = Instant.ZERO.saturatingAdd(Duration.millis(ms));
		if (at.lt(clock.now())) throw new Error(`clock is past ${ms} ms`);
		return at.since(clock.now());
	};
	clock.jump(to(initial));
	return {
		set: (ms: number) => clock.jump(to(ms)),
		advanceTo: (ms: number) => clock.advance(to(ms)),
		stepWall: (ms: number) => clock.stepWall(Wall.unixMillis(ms)),
		installed,
	};
}

// A session-fed copy owes holes; an in-process producer does not. Received without a max age,
// it has no publisher limit, as a decoded TRACK_INFO without one does.
function receivedTrack(info: Parameters<TrackProducer["accept"]>[0] = {}) {
	const producer = new TrackProducer("test", { maxAge: null, ...info });
	hooks.receiveTrack(producer);
	return producer;
}

function putGroup(producer: TrackProducer, key: bigint, millis?: number) {
	const group = hooks.createEmpty(producer, key);
	if (millis !== undefined) group.writeFrame(textFrame("x", Timestamp.fromMillis(millis)));
	group.finish();
}

// Append the next group, a finished one-frame group presenting at `millis`, as the Rust
// `append_at` does: keys count up from 0 whatever the media time says. Returns its key.
function appendAt(producer: TrackProducer, millis: number, text = "x"): bigint {
	const group = hooks.appendNext(producer);
	group.writeFrame(textFrame(text, Timestamp.fromMillis(millis)));
	group.finish();
	return group.start;
}

// Append the next group presenting at its key in milliseconds, as the Rust `append_frozen`
// does: a timeline that barely advances, since starts strictly increase and can't stop.
function appendFrozen(producer: TrackProducer, text = "x"): bigint {
	const group = hooks.appendNext(producer);
	group.writeFrame(textFrame(text, Timestamp.fromMillis(Number(group.start))));
	group.finish();
	return group.start;
}

// A latest join that waits at most `max` for a hole: the budget a received copy's ordered
// reader is held to, while the join places at the first group that arrives.
function latest(max: Duration | null): Subscription {
	return { ranges: [{ start: { live: { min: null, max } } }] };
}

// A join taking every group still within `max` milliseconds, the oldest included.
function within(max: number): Subscription {
	return withMax({ delay: { max: Duration.millis(max) } });
}

function drainOrdered(reader: import("./track.ts").Ordered) {
	const keys: bigint[] = [];
	for (let group = reader.tryNextGroup(); group; group = reader.tryNextGroup()) {
		keys.push(group.start);
		group.close();
	}
	return keys;
}

test("ordered reads wait only for subscription-owed groups", () => {
	manualTime(0);
	for (const received of [false, true]) {
		const producer = received ? receivedTrack() : hooks.pendingTrack("test");
		const reader = producer.subscribe(latest(Duration.millis(1000))).ordered();
		putGroup(producer, 0n);
		putGroup(producer, 2n);
		expect(drainOrdered(reader)).toEqual(received ? [0n] : [0n, 2n]);
		putGroup(producer, 1n);
		expect(drainOrdered(reader)).toEqual(received ? [1n, 2n] : []);
		reader.close();
		producer.finish();
		producer.close();
	}
});

// A finite live join from group 0 and an unlimited one placed at group 2 alone: group 2 is owed
// without a limit, whatever the finite budget gives up below or above it.
function finiteAndUnlimited(): Subscription {
	return {
		ranges: [
			{ start: { live: { min: null, max: Duration.millis(50) } } },
			{ start: { live: { min: null, max: null } }, end: 2n },
		],
		placed: new Map([
			[0, 0n],
			[1, 2n],
		]),
	};
}

// A gap's first owed group speaks for the rest only under its own budget: one a finite live join
// alone covers going stale leaves one an unlimited join covers still owed. Mirrors the Rust
// `an_ordered_read_judges_each_budget_of_a_gap_on_its_own`.
test("an ordered read judges each budget of a gap on its own", () => {
	const clock = manualTime(0);
	const producer = receivedTrack();
	const reader = producer.subscribe(finiteAndUnlimited()).ordered();
	try {
		putGroup(producer, 0n);
		putGroup(producer, 3n);
		expect(drainOrdered(reader)).toEqual([0n]);
		clock.set(50);
		expect(drainOrdered(reader)).toEqual([]);
		// Group 1 is judged again against group 2, its successor now.
		putGroup(producer, 2n);
		clock.set(100);
		expect(drainOrdered(reader)).toEqual([2n, 3n]);
	} finally {
		reader.close();
		producer.finish();
		producer.close();
	}
});

// An overtaken group passes the owed groups below it only where its own budget gives them up: one an
// unlimited join owes still holds the read.
test("an ordered read of an overtaken group keeps waiting on a hole a wider budget owes", () => {
	const clock = manualTime(0);
	const producer = receivedTrack();
	const reader = producer.subscribe(finiteAndUnlimited()).ordered();
	try {
		putGroup(producer, 0n);
		putGroup(producer, 3n);
		putGroup(producer, 4n);
		expect(drainOrdered(reader)).toEqual([0n]);
		clock.set(50);
		expect(drainOrdered(reader)).toEqual([]);
		putGroup(producer, 2n);
		clock.set(100);
		expect(drainOrdered(reader)).toEqual([2n, 3n, 4n]);
	} finally {
		reader.close();
		producer.finish();
		producer.close();
	}
});

// A group handed out going stale under its budget says nothing of a gap below it under a wider
// one: the gap stays owed, so the group landing late is still handed out. Mirrors the Rust
// `a_stale_group_forgets_no_gap_a_wider_budget_owes`.
test("a stale group forgets no gap a wider budget owes", () => {
	const clock = manualTime(0);
	const producer = receivedTrack();
	const reader = producer.subscribe(finiteAndUnlimited());
	try {
		putGroup(producer, 0n);
		putGroup(producer, 3n);
		putGroup(producer, 4n);
		expect(drain(reader)).toEqual([4n, 3n, 0n]);
		clock.set(50);
		putGroup(producer, 5n);
		expect(drain(reader)).toEqual([5n]);
		putGroup(producer, 2n);
		expect(drain(reader)).toEqual([2n]);
	} finally {
		reader.close();
		producer.finish();
		producer.close();
	}
});

test("an ordered read of an overtaken group stops waiting on holes below it", () => {
	const clock = manualTime(0);
	const producer = receivedTrack();
	const reader = producer.subscribe(latest(Duration.millis(50))).ordered();
	// A wider subscriber keeps the ledger's gaps open past this reader's budget.
	const wide = producer.subscribe(latest(Duration.millis(1000)));
	try {
		putGroup(producer, 0n);
		expect(drainOrdered(reader)).toEqual([0n]);
		putGroup(producer, 3n);
		// Group 2 arrives late: its successor puts it past the budget at 50 ms, while hole 1,
		// succeeded by group 2, is spared until 90 ms.
		clock.set(40);
		putGroup(producer, 2n);
		expect(drainOrdered(reader)).toEqual([]);
		// The read would wait only on hole 1, so it passes that and reads what landed.
		clock.set(60);
		expect(drainOrdered(reader)).toEqual([2n, 3n]);
	} finally {
		reader.close();
		wide.close();
		producer.finish();
		producer.close();
	}
});

test("an ordered owed hole follows media time and a lower successor", async () => {
	manualTime(0);
	const producer = receivedTrack({ timescale: Timescale.MILLI });
	const reader = producer.subscribe(latest(Duration.millis(1000))).ordered();
	try {
		putGroup(producer, 0n, 0);
		expect(drainOrdered(reader)).toEqual([0n]);
		const edge = hooks.createEmpty(producer, 4n);
		edge.writeFrame(textFrame("edge", Timestamp.fromMillis(4000)));
		expect(drainOrdered(reader)).toEqual([]);
		let resolved = false;
		const pending = reader.nextGroup().then((group) => {
			resolved = true;
			return group;
		});
		// The nearer successor puts group 1's reach behind the edge immediately.
		putGroup(producer, 2n, 2000);
		await settle();
		expect(resolved).toBe(true);
		expect((await pending)?.start).toBe(2n);
		expect(drainOrdered(reader)).toEqual([]); // Group 3 is still owed.
		edge.writeFrame(textFrame("within", Timestamp.fromMillis(4999)));
		expect(drainOrdered(reader)).toEqual([]);
		const deadline = reader.nextGroup();
		edge.writeFrame(textFrame("deadline", Timestamp.fromMillis(5000)));
		await settle();
		expect((await deadline)?.start).toBe(4n);
		edge.finish();
	} finally {
		reader.close();
		producer.finish();
		producer.close();
	}
});

// A start asked under a max age is only where that max age left off, so a wider join may start lower,
// where one asked for every group is where the feed starts for good. Mirrors the Rust
// `Producer::start_limited`.
test("a start its max age limited bounds no wider join", () => {
	manualTime(0);
	for (const limited of [false, true]) {
		const producer = receivedTrack({ timescale: Timescale.MILLI });
		hooks.startTrack(producer, { start: 5n, limited });
		if (limited) hooks.dropTrackGroups(producer, 0n, 5n, staleHole(1000));
		for (let key = 5n; key < 10n; key++) putGroup(producer, key, Number(key) * 1000);
		const wide = producer.subscribe({ ranges: [{ start: { live: { min: null, max: Duration.secs(60) } } }] });
		expect(hooks.joinStart(wide, 0n, 1000)).toBe(8n);
		expect(hooks.joinStart(wide, 0n, 60_000)).toBe(limited ? 0n : 5n);
		wide.close();
		producer.close();
	}
});

// A pre-07 update gets no fresh START: its publisher places a startless join afresh and re-offers
// what lies below the old START, so an ordered reader reaching below it waits for that re-offer
// rather than passing it. Groups reaching far past the max go stale once a successor lands.
test("an ordered reader owes the groups below a restated START", async () => {
	const clock = manualTime(0);
	const producer = receivedTrack({ timescale: Timescale.MILLI });
	hooks.startTrack(producer, { start: 5n });
	for (let key = 5n; key < 10n; key++) putGroup(producer, key, Number(key) * 1000);
	await clock.advanceTo(10);
	const reader = producer
		.subscribe({ ranges: [{ start: { live: { min: null, max: Duration.millis(6500) } } }] })
		.ordered();
	hooks.restateTrack(producer);
	try {
		expect(drainOrdered(reader)).toEqual([]);
		for (const key of [2n, 3n, 4n]) putGroup(producer, key, Number(key) * 1000);
		await settle();
		expect(drainOrdered(reader)).toEqual([2n, 3n, 4n, 5n, 6n, 7n, 8n, 9n]);
	} finally {
		reader.close();
		producer.finish();
		producer.close();
	}
});

test("an ordered owed hole wakes when its ledger gap folds", async () => {
	const clock = manualTime(0);
	const producer = receivedTrack();
	const reader = producer.subscribe(latest(Duration.millis(50))).ordered();
	try {
		putGroup(producer, 0n);
		expect(drainOrdered(reader)).toEqual([0n]);
		const opener = hooks.createEmpty(producer, 2n);
		await clock.advanceTo(40);
		putGroup(producer, 3n);
		hooks.abortGroup(opener, new StreamError(StreamCode.Cancel));
		let resolved = false;
		const pending = reader.nextGroup().then((group) => {
			resolved = true;
			return group;
		});
		await clock.advanceTo(49);
		expect(resolved).toBe(false);
		await clock.advanceTo(50);
		expect(resolved).toBe(true);
		expect((await pending)?.start).toBe(3n);
		expect(drainOrdered(reader)).toEqual([]);
	} finally {
		reader.close();
		producer.finish();
		producer.close();
	}
});

test("ordered owed holes follow zero, narrowed, unlimited, and publisher budgets", async () => {
	const clock = manualTime(0);
	for (const maxDelay of [Duration.ZERO, Duration.millis(1000), null]) {
		const producer = receivedTrack();
		const reader = producer.subscribe(latest(maxDelay)).ordered();
		putGroup(producer, 0n);
		expect(drainOrdered(reader)).toEqual([0n]);
		putGroup(producer, 2n);
		expect(drainOrdered(reader)).toEqual(maxDelay?.isZero() ? [2n] : []);
		if (maxDelay === null) {
			// A wire that never names a start gives a hole up a grace after it is late, however
			// unbounded the budget. Mirrors the Rust `next_group_waits_on_an_owed_group_within_the_budget`.
			const pending = reader.nextGroup();
			await clock.advanceTo(GRACE.asMillis());
			expect((await pending)?.start).toBe(2n);
		} else if (!maxDelay.isZero()) {
			const pending = reader.nextGroup();
			reader.update(latest(Duration.ZERO));
			expect((await pending)?.start).toBe(2n);
		}
		reader.close();
		producer.finish();
		producer.close();
	}
	{
		// A wire that names every start waits for the hole however long it takes.
		const producer = receivedTrack();
		hooks.proveTrack(producer);
		const reader = producer.subscribe(latest(null)).ordered();
		putGroup(producer, 0n);
		putGroup(producer, 2n);
		expect(drainOrdered(reader)).toEqual([0n]);
		await clock.advanceTo(3_600_000);
		expect(drainOrdered(reader)).toEqual([]);
		putGroup(producer, 1n);
		expect(drainOrdered(reader)).toEqual([1n, 2n]);
		reader.close();
		producer.close();
	}
	const producer = receivedTrack({ maxAge: Duration.millis(50) });
	const reader = producer.subscribe(latest(null)).ordered();
	putGroup(producer, 0n);
	putGroup(producer, 2n);
	expect(drainOrdered(reader)).toEqual([0n]);
	const pending = reader.nextGroup();
	await clock.advanceTo(3_600_050);
	expect((await pending)?.start).toBe(2n);
	reader.close();
	producer.finish();
	producer.close();
});

// The budget dates the hole from when its successor arrived, not from when the reader began
// waiting, so a wake partway there (a timer, another group, an update) must not push it out.
test("an ordered owed hole is given up at its deadline however the clock steps there", async () => {
	for (const steps of [[1000], [999, 1000], [500, 1000], [250, 500, 750, 1000]]) {
		const clock = manualTime(0);
		const producer = receivedTrack();
		const reader = producer.subscribe(latest(Duration.millis(1000))).ordered();
		try {
			putGroup(producer, 0n);
			putGroup(producer, 2n);
			expect(drainOrdered(reader)).toEqual([0n]);
			await clock.advanceTo(200);
			const pending = reader.nextGroup();
			for (const at of steps.slice(0, -1)) {
				await clock.advanceTo(at);
				if (at === 500) putGroup(producer, 3n);
				if (at === 750) reader.update(latest(Duration.millis(1000)));
				expect(await settled(pending)).toBe(false);
			}
			await clock.advanceTo(steps[steps.length - 1]);
			expect(await settled(pending)).toBe(true);
			expect((await pending)?.start).toBe(2n);
		} finally {
			reader.close();
			producer.finish();
			producer.close();
			clock.installed.close();
		}
	}
});

test("wanted reflects subscriber demand and clears when the last one leaves", async () => {
	const producer = new TrackProducer("test", {});

	// No subscribers: no demand.
	expect(producer.demand().wanted.peek()).toBe(false);

	const a = producer.subscribe();
	const b = producer.subscribe().ordered();
	expect(producer.demand().wanted.peek()).toBe(true);

	// Closing one of two keeps demand.
	a.close();
	expect(producer.demand().wanted.peek()).toBe(true);

	// Closing the last subscriber drops demand. The consumer wire awaits this
	// to tear an idle upstream down.
	b.close();
	await unwanted(producer.demand());
	expect(producer.demand().wanted.peek()).toBe(false);
});

test("a producer never self-closes on zero demand: a publisher keeps serving new subscribers", async () => {
	const producer = new TrackProducer("video", {});

	// Demand comes and goes...
	const a = producer.subscribe();
	a.close();
	await unwanted(producer.demand());

	// ...but the producer stays open (only the wire acts on unwanted demand, not the producer),
	// so a publisher writing to a track nobody is watching is unaffected.
	expect(producer.closed.peek()).toBeUndefined();

	// A later subscriber still works and replays the cache.
	producer.writeFrame(textFrame("still here", Timestamp.unscaled(0n)));
	const b = producer.subscribe().ordered();
	expect(await b.readFrame().then(frameText)).toBe("still here");
	expect(producer.demand().wanted.peek()).toBe(true);
});

test("unwanted resolves immediately when there was never any demand", async () => {
	const producer = new TrackProducer("video", {});
	// No subscriber was ever attached; the wait must not hang.
	await unwanted(producer.demand());
	expect(producer.demand().wanted.peek()).toBe(false);
});

test("wanted stays set across churn while at least one subscriber remains", async () => {
	const producer = new TrackProducer("video", {});

	const a = producer.subscribe();
	// Rapidly add and drop extra subscribers; `a` keeps demand asserted throughout.
	for (let i = 0; i < 20; i++) {
		const t = producer.subscribe();
		t.close();
		expect(producer.demand().wanted.peek()).toBe(true);
	}

	a.close();
	await unwanted(producer.demand());
	expect(producer.demand().wanted.peek()).toBe(false);
});

// Append a group of a 3 byte first frame and a `delta` byte delta to an untimed track.
function refreshGroup(producer: TrackProducer, delta: number): void {
	const group = hooks.appendNext(producer);
	group.writeFrame({ payload: enc.encode("key"), timestamp: Timestamp.unscaled(group.start) });
	if (delta > 0) group.writeFrame({ payload: new Uint8Array(delta), timestamp: Timestamp.unscaled(group.start) });
	group.finish();
}

// The group start the producer's readers ask for while it is past every key written.
function asked(producer: TrackProducer): bigint | undefined {
	return hooks.demandAsked(producer.demand()).peek();
}

// Whether the producer's readers ask for a new group now.
function refreshing(producer: TrackProducer): boolean {
	return producer.demand().refresh.peek();
}

test("wanted follows the first consumer", async () => {
	const producer = new TrackProducer("test", { refresh: { ratio: 1 } });
	expect(producer.demand().wanted.peek()).toBe(false);
	expect(refreshing(producer)).toBe(false);

	const subscriber = producer.subscribe();
	expect(producer.demand().wanted.peek()).toBe(true);
	expect(refreshing(producer)).toBe(true);
	refreshGroup(producer, 0);
	expect(refreshing(producer)).toBe(false);

	subscriber.close();
	await unwanted(producer.demand());
	expect(producer.demand().wanted.peek()).toBe(false);
});

// The cached group is served either way: refresh is a request, not a hold.
test("a join over the refresh ratio wants the group after the newest", async () => {
	for (const [delta, wanted] of [
		[0, undefined],
		[3, undefined],
		[4, 1n],
	] as const) {
		const producer = new TrackProducer("test", { refresh: { ratio: 1 } });
		refreshGroup(producer, delta);
		const subscriber = producer.subscribe();
		expect(asked(producer)).toBe(wanted);
		expect(refreshing(producer)).toBe(wanted !== undefined);
		expect((await subscriber.recvGroup())?.start).toBe(0n);
		subscriber.close();
	}
});

// A frame still arriving weighs what it wrote so far against frame 0.
test("a streamed frame counts toward the refresh ratio as it arrives", () => {
	const producer = new TrackProducer("test", { refresh: { ratio: 1 } });
	const group = hooks.appendNext(producer);
	group.writeFrame({ payload: enc.encode("key"), timestamp: Timestamp.unscaled(group.start) });
	const frame = group.createFrame({ size: 4, timestamp: Timestamp.unscaled(group.start) });
	frame.write(new Uint8Array(2));
	const early = producer.subscribe();
	expect(asked(producer)).toBeUndefined();
	early.close();
	frame.write(new Uint8Array(2));
	const late = producer.subscribe();
	expect(asked(producer)).toBe(1n);
	late.close();
});

test("joins coalesce until the group lands", () => {
	const producer = new TrackProducer("test", { refresh: { ratio: 1 } });
	refreshGroup(producer, 4);
	const subscribers = [producer.subscribe()];
	expect(asked(producer)).toBe(1n);
	subscribers.push(producer.subscribe());
	expect(asked(producer)).toBe(1n);

	// Group 1 answers it, and a join under its ratio asks nothing more.
	refreshGroup(producer, 0);
	expect(asked(producer)).toBeUndefined();
	subscribers.push(producer.subscribe());
	expect(asked(producer)).toBeUndefined();

	refreshGroup(producer, 4);
	subscribers.push(producer.subscribe());
	expect(asked(producer)).toBe(3n);
	expect(refreshing(producer)).toBe(true);
	for (const subscriber of subscribers) subscriber.close();
});

test("joins without refresh ask for no group", () => {
	const producer = new TrackProducer("test", {});
	refreshGroup(producer, 1000);
	const subscriber = producer.subscribe();
	expect(asked(producer)).toBeUndefined();
	subscriber.close();
});

test("a fixed start is no join", () => {
	const producer = new TrackProducer("test", { refresh: { ratio: 1 } });
	refreshGroup(producer, 4);
	const subscriber = producer.subscribe({ ranges: [{ start: 0n }] });
	expect(asked(producer)).toBeUndefined();
	subscriber.close();
});

test("a refresh without an interval is judged by the ratio", () => {
	const producer = new TrackProducer("test", { refresh: { ratio: 1 } });
	const subscriber = producer.subscribe();
	refreshGroup(producer, 3);
	void subscriber.refresh();
	expect(asked(producer)).toBeUndefined();
	refreshGroup(producer, 4);
	void subscriber.refresh();
	expect(asked(producer)).toBe(2n);
	subscriber.close();
});

test("a refresh without opting in asks nothing", async () => {
	const clock = manual();
	const producer = new TrackProducer("test", {});
	const subscriber = producer.subscribe();
	refreshGroup(producer, 0);
	void subscriber.refresh();
	await clock.advance(Duration.secs(3600));
	expect(refreshing(producer)).toBe(false);
	subscriber.close();
});

// The interval caps how often a one-frame track makes groups: a request asks at once when the
// newest group is old enough, and otherwise waits until it is, then asks once however many
// readers asked meanwhile. A group landing first answers it.
test("an interval defers a refresh until the newest group is old enough", async () => {
	const clock = manual();
	const interval = Duration.secs(5);
	const producer = new TrackProducer("test", { refresh: { interval } });
	const subscriber = producer.subscribe();
	expect(refreshing(producer)).toBe(true);
	refreshGroup(producer, 0);
	expect(refreshing(producer)).toBe(false);

	await clock.advance(Duration.secs(2));
	void subscriber.refresh();
	const late = producer.subscribe();
	expect(refreshing(producer)).toBe(false);
	await clock.advance(Duration.secs(2));
	expect(refreshing(producer)).toBe(false);
	await clock.advance(Duration.secs(1));
	expect(refreshing(producer)).toBe(true);
	expect(asked(producer)).toBe(1n);
	refreshGroup(producer, 0);
	expect(refreshing(producer)).toBe(false);

	// A request made long after the newest group asks at once.
	await clock.advance(Duration.secs(60));
	void late.refresh();
	expect(refreshing(producer)).toBe(true);
	refreshGroup(producer, 0);

	// A group landing while a request waits answers it.
	void subscriber.refresh();
	refreshGroup(producer, 0);
	await clock.advance(interval);
	expect(refreshing(producer)).toBe(false);

	late.close();
	subscriber.close();
});

test("a deferred refresh wakes the publisher", async () => {
	const clock = manual();
	const producer = new TrackProducer("test", { refresh: { interval: Duration.secs(5) } });
	const subscriber = producer.subscribe();
	refreshGroup(producer, 0);
	void subscriber.refresh();

	let woken = 0;
	const dispose = producer.demand().refresh.subscribe((refresh) => {
		if (refresh) woken++;
	});
	await clock.advance(Duration.secs(4));
	expect(woken).toBe(0);
	await clock.advance(Duration.secs(1));
	expect(woken).toBe(1);
	expect(refreshing(producer)).toBe(true);

	dispose();
	subscriber.close();
});

// With both, a join must outweigh the ratio, while a refresh needs only the interval.
test("a refresh skips the ratio when an interval is declared", async () => {
	const clock = manual();
	const producer = new TrackProducer("test", { refresh: { ratio: 1, interval: Duration.secs(1) } });
	const subscriber = producer.subscribe();
	refreshGroup(producer, 0);
	await clock.advance(Duration.secs(1));
	const join = producer.subscribe();
	expect(refreshing(producer)).toBe(false);
	void subscriber.refresh();
	expect(refreshing(producer)).toBe(true);

	join.close();
	subscriber.close();
});

// How a refresh promise settled so far, without waiting on it.
function watch(promise: Promise<void>): { readonly done: boolean; readonly error: unknown } {
	const state: { done: boolean; error: unknown } = { done: false, error: undefined };
	promise.then(
		() => {
			state.done = true;
		},
		(error: unknown) => {
			state.done = true;
			state.error = error;
		},
	);
	return state;
}

// Let settled promises run their reactions.
async function flush(): Promise<void> {
	for (let i = 0; i < 3; i++) await Promise.resolve();
}

// A one-frame track whose refresh interval is 5s, with a subscriber, and a group made at time zero.
function intervalTrack(): { producer: TrackProducer; subscriber: ReturnType<TrackProducer["subscribe"]> } {
	const producer = new TrackProducer("test", { refresh: { interval: Duration.secs(5) } });
	const subscriber = producer.subscribe();
	refreshGroup(producer, 0);
	return { producer, subscriber };
}

// A refresh resolves once it is sent: after the interval, when the publisher reads it. Every
// caller in one interval window shares the one request and resolves with it.
test("concurrent refreshes resolve once the request is sent", async () => {
	const clock = manual();
	const { producer, subscriber } = intervalTrack();
	const first = watch(subscriber.refresh());
	await clock.advance(Duration.secs(2));
	const second = watch(subscriber.refresh());
	const other = producer.subscribe().ordered();
	const third = watch(other.refresh());
	await flush();
	expect([first.done, second.done, third.done]).toEqual([false, false, false]);

	await clock.advance(Duration.secs(3));
	await flush();
	expect(first.done).toBe(false);
	expect(refreshing(producer)).toBe(true);
	await flush();
	expect([first.done, second.done, third.done]).toEqual([true, true, true]);
	const later = watch(subscriber.refresh());
	await flush();
	expect(later.done).toBe(true);
	expect(asked(producer)).toBe(1n);

	other.close();
	subscriber.close();
});

// A publisher that answers each request as it reads it, within the same batch, still sees the next
// request a caller makes as soon as the first resolves.
test("a refresh made right after one is answered still reaches the publisher", async () => {
	const producer = new TrackProducer("test", { refresh: { interval: Duration.secs(0) } });
	const subscriber = producer.subscribe();
	refreshGroup(producer, 0);
	let answered = 0;
	const dispose = producer.demand().refresh.subscribe((asking) => {
		if (!asking) return;
		answered++;
		refreshGroup(producer, 0);
	});
	try {
		await subscriber.refresh();
		const second = watch(subscriber.refresh());
		for (let i = 0; i < 4 && !second.done; i++) await flush();
		expect(second).toEqual({ done: true, error: undefined });
		expect(answered).toBe(2);
	} finally {
		dispose();
		subscriber.close();
	}
});

// Aborting the last caller's refresh before it is sent withdraws the request, but not one another
// caller still waits on, one a join also made, or one already sent.
test("aborting a refresh withdraws an unsent request", async () => {
	const clock = manual();
	const { producer, subscriber } = intervalTrack();
	const deferred = new AbortController();
	const withdrawn = watch(subscriber.refresh({ signal: deferred.signal }));
	deferred.abort(new Error("gave up"));
	await flush();
	expect(withdrawn.error).toEqual(new Error("gave up"));
	await clock.advance(Duration.secs(5));
	expect(refreshing(producer)).toBe(false);

	// Due, but not yet read.
	const due = new AbortController();
	const dueWithdrawn = watch(subscriber.refresh({ signal: due.signal }));
	due.abort();
	await flush();
	expect(dueWithdrawn.done).toBe(true);
	expect(refreshing(producer)).toBe(false);

	const kept = new AbortController();
	const keptRefresh = watch(subscriber.refresh({ signal: kept.signal }));
	const dropped = new AbortController();
	void subscriber.refresh({ signal: dropped.signal }).catch(() => {});
	dropped.abort();
	expect(refreshing(producer)).toBe(true);
	await flush();
	expect(keptRefresh.done).toBe(true);
	kept.abort();
	expect(refreshing(producer)).toBe(true);
	refreshGroup(producer, 0);

	const join = new AbortController();
	void subscriber.refresh({ signal: join.signal }).catch(() => {});
	const joiner = producer.subscribe();
	join.abort();
	await clock.advance(Duration.secs(5));
	expect(refreshing(producer)).toBe(true);

	const aborted = new AbortController();
	aborted.abort(new Error("before"));
	await expect(subscriber.refresh({ signal: aborted.signal })).rejects.toThrow("before");

	joiner.close();
	subscriber.close();
});

// A refresh resolves without sending anything when there is nothing to send or a group answers it
// first, and rejects when the track closes first.
test("a refresh ends with the group or the track", async () => {
	const plain = new TrackProducer("plain", {});
	const reader = plain.subscribe();
	refreshGroup(plain, 0);
	await reader.refresh();
	reader.close();

	const { producer, subscriber } = intervalTrack();
	const answered = watch(subscriber.refresh());
	refreshGroup(producer, 0);
	await flush();
	expect(answered).toEqual({ done: true, error: undefined });

	const closed = watch(subscriber.refresh());
	hooks.abortTrack(producer, new Error("gone"));
	await flush();
	expect(closed.error).toEqual(new Error("gone"));
	// A refresh asked after the close rejects too rather than waiting forever.
	await expect(subscriber.refresh()).rejects.toThrow("gone");
	const finished = intervalTrack();
	finished.producer.finish();
	finished.producer.close();
	await expect(finished.subscriber.refresh()).rejects.toThrow("closed before the refresh was sent");
	finished.subscriber.close();
	subscriber.close();
});

test("refresh validates its ratio and rounds its interval up to a millisecond", () => {
	expect(() => authoredInfo({ refresh: { ratio: -1 } })).toThrow(RangeError);
	expect(() => authoredInfo({ refresh: { ratio: 0.5 } })).toThrow(RangeError);
	expect(() => authoredInfo({ refresh: { ratio: 2 ** 32 } })).toThrow(RangeError);
	expect(() => authoredInfo({ refresh: { interval: Duration.millis(Number.MAX_SAFE_INTEGER + 1) } })).toThrow(
		RangeError,
	);
	expect(authoredInfo({ refresh: { ratio: 0 } }).refresh).toEqual({ ratio: 0, interval: null });
	expect(authoredInfo().refresh).toEqual({ ratio: null, interval: null });
	expect(authoredInfo({ refresh: { interval: Duration.micros(1500) } }).refresh.interval?.asMillis()).toBe(2);
});

test("rescale matches the track's timeline, rounded down as Rust's convert does", () => {
	const timed = { timescale: Timescale.MILLI };
	const rescaled = rescale(timed, Timestamp.fromMicros(2_400));
	expect(rescaled?.value).toBe(2);
	expect(rescaled?.scale).toBe(Timescale.MILLI);
	// Halfway and fractional values round down too, where Math.round would give 2 and 3.
	expect(rescale(timed, Timestamp.fromMicros(1_500))?.value).toBe(1);
	expect(rescale(timed, new Timestamp(2.6, Timescale.MILLI))?.value).toBe(2);
	expect(rescale(timed, new Timestamp(1_500.7, Timescale.MICRO))?.value).toBe(1);
	// An aligned value keeps it exactly, where float division gives 4611686020.999999.
	expect(rescale(timed, new Timestamp(4_611_686_021_000_000, Timescale.NANO))?.value).toBe(4_611_686_021);
	// One instant, one result, whatever scale it came from: 2.5/3 s and 5/6 s agree exactly.
	const fine = { timescale: Timescale(Number.MAX_SAFE_INTEGER) };
	const half = rescale(fine, new Timestamp(2.5, Timescale(3)))?.value;
	expect(half).toBe(7_505_999_378_950_825);
	expect(rescale(fine, new Timestamp(5, Timescale(6)))?.value).toBe(half);
	// The same binary value at two scales floors alike, below 0.117 s: 116 ms, as Rust converts it.
	expect(rescale(timed, new Timestamp(0.11699999999999999, Timescale.SECOND))?.value).toBe(116);
	expect(rescale(timed, new Timestamp(131730289100587, Timescale(1125899906842624)))?.value).toBe(116);
	expect(() => rescale(timed, Timestamp.unscaled(2n))).toThrow(TimestampMismatch);
	const huge = new Timestamp(Number.MAX_SAFE_INTEGER, Timescale.MILLI);
	expect(() => rescale({ timescale: Timescale.NANO }, huge)).toThrow(TimestampMismatch);

	const key = Timestamp.unscaled(2n);
	expect(rescale({}, key)).toBe(key);
	expect(rescale({ timescale: null }, key)).toBe(key);
	expect(() => rescale({}, Timestamp.fromMillis(1))).toThrow(TimestampMismatch);
	// A scale-less frame carries its group's key, so another key is a mismatch.
	expect(rescaleIn({ timescale: null }, key, 2n)).toBe(key);
	expect(() => rescaleIn({ timescale: null }, key, 3n)).toThrow(TimestampMismatch);
	expect(rescaleIn(timed, Timestamp.fromMillis(1), 3n).value).toBe(1);
});

// The in-range datagrams, sent between the dropped ones, show the reader is live, so the

// A received compressed datagram inflates far past its wire size, so each reader inflates

// Datagrams and groups are separate channels that share only a sequence namespace, so

test("subscriber options and updates are forwarded to the producer's aggregate", async () => {
	const producer = new TrackProducer("test", {});
	const track = producer.subscribe(withMax({ delay: { max: Duration.ZERO }, ranges: [{ start: 0n }] }));

	// The initial options are available before the request is accepted or put on the wire. No
	// range joins live, so no Min Age is stated.
	expect(producer.subscription.peek()).toEqual(
		withMax({
			priority: 0,
			delay: { max: Duration.millis(0) },
			order: "descending",
			ranges: [{ start: 0n }],
		}),
	);

	// The wire layer watches the producer's signal to emit SUBSCRIBE_UPDATE.
	const next = producer.subscription.changed();
	track.update(
		withMax({
			priority: 7,
			delay: { max: Duration.millis(250) },
			order: "ascending",
			ranges: [{ start: 2n, end: 8n }],
		}),
	);
	expect(await next).toEqual(
		withMax({
			priority: 7,
			delay: { max: Duration.millis(250) },
			order: "ascending",
			ranges: [{ start: 2n, end: 8n }],
		}),
	);
});

test("subscriber delay, maxAge, and maxDelay are refused before defaults or updates take effect", () => {
	const producer = new TrackProducer("test", {});
	const track = producer.subscribe({
		ranges: [{ start: { live: { min: null, max: Duration.millis(250) } } }],
	});
	const original = producer.subscription.peek();
	const replacement = "use a live range's max";

	for (const maxAge of [Duration.millis(500), undefined]) {
		expect(() => producer.subscribe({ maxAge } as Subscription)).toThrow(replacement);
		const options = { maxDelay: Duration.millis(100), maxAge } as Subscription;
		expect(() => producer.subscribe(options)).toThrow(TypeError);
		expect(() => track.update(options)).toThrow(replacement);
		expect(() => producer.subscribe({ maxDelay: Duration.millis(100) } as Subscription)).toThrow(replacement);
		// The removed subscription-wide budget, which each live range's max replaced.
		const delay = { delay: { max: Duration.millis(100) } } as Subscription;
		expect(() => producer.subscribe(delay)).toThrow(TypeError);
		expect(() => track.update(delay)).toThrow(replacement);
		expect(producer.subscription.peek()).toEqual(original);
	}

	// The publisher's own staleness bound keeps its distinct maxAge field.
	producer.accept({ maxAge: Duration.millis(500) });
	track.close();
	producer.finish();
	producer.close();
});

// A typo from plain JS would otherwise be served as the default without a word.
test("an unknown subscriber order is refused", () => {
	const producer = new TrackProducer("test", {});
	expect(() => producer.subscribe({ order: "newest" } as unknown as Subscription)).toThrow(TypeError);
	expect(producer.subscription.peek()).toBeUndefined();
	producer.finish();
	producer.close();
});

test("a fractional live max is rounded up before the wire sees it", async () => {
	const producer = new TrackProducer("test", {});
	const live = (max: number): Subscription => ({
		ranges: [{ start: { live: { min: null, max: Duration.millis(max) } } }],
	});

	// Subscribers derive a max from measurements (a jitter estimate scaled off RTT), so a
	// fractional millisecond is expected. The wire encodes it as a varint, which throws on a
	// non-integer, and rounding down would shorten a budget the subscriber asked for.
	const track = producer.subscribe(live(38.75));
	expect(producer.subscription.peek()?.ranges).toEqual(live(39).ranges);

	const next = producer.subscription.changed();
	track.update(live(500.25));
	expect((await next)?.ranges).toEqual(live(501).ranges);

	// The publisher half of the budget lands on the wire through TRACK_INFO, with the same hazard.
	producer.accept({ maxAge: Duration.millis(1000.5) });
	expect((await producer.info()).maxAge).toEqual(Duration.millis(1001));
});

test("a live max or maxAge past the wire's millisecond range is refused", () => {
	const producer = new TrackProducer("test", {});

	expect(() => producer.accept({ maxAge: Duration.millis(Number.MAX_SAFE_INTEGER + 1) })).toThrow(RangeError);
	const max = Duration.millis(Number.MAX_SAFE_INTEGER + 1);
	expect(() => producer.subscribe({ ranges: [{ start: { live: { min: null, max } } }] })).toThrow(RangeError);
});

test("priority -128..=127 is accepted and anything outside is refused", () => {
	const producer = new TrackProducer("video", {});
	producer.accept({ priority: 127 });
	expect(producer.priority).toBe(127);
	expect(
		topPolicy(new TrackProducer("audio", {}).subscribe(everyRange({}, { priority: -128 })).subscription.peek())
			?.priority,
	).toBe(-128);
	expect(() => producer.accept({ priority: 128 })).toThrow(RangeError);
	expect(() => producer.accept({ priority: -129 })).toThrow(RangeError);
	expect(() => producer.accept({ priority: 1.5 })).toThrow(RangeError);
	expect(() => producer.subscribe(everyRange({}, { priority: 128 }))).toThrow(RangeError);
});

test("authoredInfo re-validates timescale and the safe maxAge bound", () => {
	expect(authoredInfo({ timescale: Timescale.MICRO }).timescale).toBe(Timescale.MICRO);
	expect(authoredInfo({ maxAge: Duration.millis(Number.MAX_SAFE_INTEGER) }).maxAge).toEqual(
		Duration.millis(Number.MAX_SAFE_INTEGER),
	);
	expect(() => authoredInfo({ timescale: 0 as Timescale })).toThrow(RangeError);
	expect(() => authoredInfo({ timescale: (Number.MAX_SAFE_INTEGER + 1) as Timescale })).toThrow(RangeError);
	expect(() => authoredInfo({ maxAge: Duration.millis(Number.MAX_SAFE_INTEGER + 1) })).toThrow(RangeError);
});

test("an authored track defaults to a zero max age, and null is unlimited", async () => {
	expect((await new TrackProducer("omitted", {}).info()).maxAge).toEqual(Duration.ZERO);
	expect((await new TrackProducer("undefined", { maxAge: undefined }).info()).maxAge).toEqual(Duration.ZERO);
	expect((await new TrackProducer("unlimited", { maxAge: null }).info()).maxAge).toBeNull();
	expect((await new TrackProducer("explicit", { maxAge: Duration.millis(5000) }).info()).maxAge).toEqual(
		Duration.millis(5000),
	);
});

// As in Rust: a first frame its group would refuse is refused before the group exists, so nothing
// below it is skipped and the same time can be retried with a valid frame.
test("a refused first frame leaves its time free to retry", () => {
	const producer = new TrackProducer("video", { timescale: Timescale.MILLI, compression: "deflate" });
	const at = Timestamp.fromMillis(5);
	const requests = producer.requests();
	expect(() => producer.appendFrame({ size: -1, timestamp: at })).toThrow(RangeError);
	expect(() => requests.createFrame({ size: 1.5, timestamp: at })).toThrow(RangeError);
	requests.close();

	// A group left behind at 5 would refuse this as at or before a held group.
	const group = producer.appendGroup(textFrame("ok", at));
	expect(group.start).toBe(5n);
	group.finish();
	producer.close();
});

// The catalog relies on this: a track that publishes one snapshot and never changes it stays
// readable to a viewer joining long after, despite the zero default max age, since only a
// superseded group goes stale and the live edge is exempt from the payload cache window.
test("a sole snapshot stays readable to a late joiner at the zero default max age", async () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("catalog", { timescale: Timescale.MILLI, compression: "deflate" });
	try {
		expect((await producer.info()).maxAge).toEqual(Duration.ZERO);
		const group = hooks.appendNext(producer);
		group.writeFrame(textFrame("snapshot", Timestamp.fromMillis(0)));
		group.finish();

		// Well past the payload cache window.
		await clock.advanceTo(10_000 + 10 * CACHE_WINDOW_MS);
		for (const ranges of [undefined, [{}]]) {
			const late = producer.subscribe(ranges ? { ranges } : undefined);
			const joined = late.tryRecvGroup();
			if (!joined) throw new Error("the sole snapshot was not served");
			expect(joined.start).toBe(0n);
			expect(await joined.readFrame().then(frameText)).toBe("snapshot");
			late.close();
		}

		// A declared end keeps the track open, so its former edge is still exempt.
		producer.finish();
		await clock.advanceTo(10_000 + 20 * CACHE_WINDOW_MS);
		const late = producer.subscribe();
		const joined = late.tryRecvGroup();
		if (!joined) throw new Error("the finished snapshot was not served");
		expect(await joined.readFrame().then(frameText)).toBe("snapshot");
		late.close();
	} finally {
		producer.close();
	}
});

test("multiple subscriber options aggregate like Rust", async () => {
	const producer = new TrackProducer("test", {});
	const join = (max: number) => ({ start: { live: { min: null, max: Duration.millis(max) } } });
	const history = { start: 10n, end: 19n, priority: 2, order: "ascending" } as const;
	const bounded = producer.subscribe({ ranges: [history] });
	const live = producer.subscribe({ ranges: [{ ...join(250), priority: 7 }] });
	const joining = producer.subscribe({ ranges: [join(0)] });
	// One starting at the oldest group, as a legacy peer's, reaches back furthest of all.
	const legacy = producer.subscribe({ ranges: [{}] });

	// A range from the oldest group with no end covers every other range at its own priority and
	// order, but none more urgent, nor one oldest first at its priority: each keeps its own policy.
	expect(producer.subscription.peek()).toEqual({ ranges: [{}, history, { ...join(250), priority: 7 }] });

	// Live joins fold into one under the widest max, beside the time ranges.
	const stated = producer.subscription.changed();
	legacy.close();
	expect((await stated)?.ranges).toEqual([history, { ...join(250), priority: 7 }]);

	joining.close();
	const narrowed = producer.subscription.changed();
	live.close();
	expect(await narrowed).toEqual({ ranges: [history] });

	const none = producer.subscription.changed();
	bounded.close();
	expect(await none).toBeUndefined();
});

// An open range reads from the oldest group, so beside a history reader the union still reaches
// the history floor and below it. A reader without ranges joins at the latest group, which reaches
// back to no span of history, so the union keeps the history reader's range beside it.
test("a reader without ranges keeps a history reader's floor", () => {
	const producer = new TrackProducer("test", {});
	const history = producer.subscribe({ ranges: [{ start: 5n, end: 8n }] });
	const open = producer.subscribe({ ranges: [{}] });
	expect(producer.subscription.peek()?.ranges).toEqual([{}]);
	expect(rangesStart(producer.subscription.peek()?.ranges ?? [])).toBeUndefined();

	open.close();
	history.close();

	const other = new TrackProducer("test", {});
	const kept = other.subscribe({ ranges: [{ start: 5n, end: 8n }] });
	const plain = other.subscribe();
	expect(other.subscription.peek()?.ranges).toEqual([
		{ start: 5n, end: 8n },
		{ start: { live: { min: Duration.ZERO, max: Duration.ZERO } } },
	]);
	plain.close();
	kept.close();
});

test("each reader reads only its own ranges, whatever the union asks for", () => {
	const producer = hooks.pendingTrack("test");
	const sparse = producer.subscribe(
		withMax({
			delay: { max: null },
			ranges: [
				{ start: 1n, end: 2n },
				{ start: 5n, end: 5n },
			],
		}),
	);
	const tail = producer.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 4n }] }));
	expect(producer.subscription.peek()?.ranges).toEqual([{ start: 1n, end: 2n }, { start: 4n }]);
	for (let key = 0n; key < 7n; key++) hooks.createEmpty(producer, key).finish();

	const read = (subscriber: typeof sparse) => {
		const got: bigint[] = [];
		for (let group = subscriber.tryRecvGroup(); group; group = subscriber.tryRecvGroup()) got.push(group.start);
		return got;
	};
	expect(read(sparse)).toEqual([5n, 2n, 1n]);
	expect(read(tail)).toEqual([6n, 5n, 4n]);

	// Replacing the ranges offers the held groups the new ones take in, never one read already.
	sparse.update(withMax({ delay: { max: null }, ranges: [{ start: 0n, end: 4n }] }));
	expect(read(sparse)).toEqual([4n, 3n, 0n]);
	producer.finish();
	expect(hooks.tryRecvGroup(sparse, false)).toEqual({ kind: "done" });
});

// Mirrors the Rust `a_bounded_read_stays_ended_until_widened` and its siblings: a read whose
// ranges all end finishes once nothing in them is left, though the track goes on.
test("a bounded read ends once its window is read, unless a cap or a wire publisher holds it", () => {
	const producer = hooks.pendingTrack("test");
	const ranges = [{ start: 1n, end: 4n }];
	const read = (subscriber: ReturnType<typeof producer.subscribe>) => {
		const got: bigint[] = [];
		for (let group = subscriber.tryRecvGroup(); group; group = subscriber.tryRecvGroup()) got.push(group.start);
		return got;
	};
	const reader = producer.subscribe(withMax({ delay: { max: null }, ranges }));
	const sequenced = producer.subscribe(withMax({ delay: { max: null }, ranges }));
	const ordered = sequenced.ordered();
	const capped = producer.subscribe(withMax({ delay: { max: null }, ranges })).withRange({ end: { excluded: 3n } });
	const parked = hooks.parked(producer.subscribe(withMax({ delay: { max: null }, ranges })));
	const open = producer.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 1n }] }));
	for (const key of [0n, 1n, 2n]) hooks.createEmpty(producer, key).finish();
	expect(read(reader)).toEqual([2n, 1n]);
	// Groups 3 and 4 may still arrive.
	expect(hooks.tryRecvGroup(reader, false)).toEqual({ kind: "idle" });

	hooks.dropTrackGroups(producer, 3n, 4n, { reason: "drop" });
	hooks.createEmpty(producer, 4n).finish();
	expect(read(reader)).toEqual([4n]);
	expect(hooks.tryRecvGroup(reader, false)).toEqual({ kind: "done" });
	expect(drainOrdered(ordered)).toEqual([1n, 2n, 4n]);
	expect(hooks.tryNextGroup(sequenced)).toEqual({ kind: "done" });
	// A wire publisher's peer would read the end of the stream as the track's.
	expect(read(parked)).toEqual([4n, 2n, 1n]);
	expect(hooks.tryRecvGroup(parked, false)).toEqual({ kind: "idle" });
	expect(read(open)).toEqual([4n, 2n, 1n]);
	expect(hooks.tryRecvGroup(open, false)).toEqual({ kind: "idle" });
	// The cap keeps group 4 out, and may rise.
	expect(read(capped)).toEqual([2n, 1n]);
	expect(hooks.tryRecvGroup(capped, false).kind).not.toBe("done");
	capped.withRange({});
	expect(read(capped)).toEqual([4n]);
	expect(hooks.tryRecvGroup(capped, false)).toEqual({ kind: "done" });

	// Replacing the ranges reads on.
	reader.update(withMax({ delay: { max: null }, ranges: [{ start: 0n, end: 5n }] }));
	expect(read(reader)).toEqual([0n]);
	expect(hooks.tryRecvGroup(reader, false)).toEqual({ kind: "idle" });
	hooks.createEmpty(producer, 5n).finish();
	expect(read(reader)).toEqual([5n]);
	expect(hooks.tryRecvGroup(reader, false)).toEqual({ kind: "done" });
});

// A subscribed copy owes a hole until its feed gives up on it, as Rust's bounded wait does.
test("a bounded read on a subscribed copy ends once its feed stops owing a hole", async () => {
	const clock = manualTime(0);
	const producer = receivedTrack();
	const reader = producer.subscribe(
		everyRange(
			{ ranges: [{ start: { live: { min: null, max: Duration.millis(1000) } }, end: 2n }] },
			{ order: "ascending" },
		),
	);
	putGroup(producer, 0n);
	putGroup(producer, 2n);
	expect(reader.tryRecvGroup()?.start).toBe(0n);
	expect(reader.tryRecvGroup()?.start).toBe(2n);
	const ended = reader.recvGroup();
	await clock.advanceTo(999);
	expect(await Promise.race([ended, Promise.resolve("waiting")])).toBe("waiting");
	await clock.advanceTo(1000);
	expect(await ended).toBeUndefined();
});

test("an ordered reader keeps a group between its ranges until the cursor passes it", () => {
	const producer = hooks.pendingTrack("test");
	// Time anchors name the group starting there, held or not, so group 1 falls between the ranges.
	hooks.startsAtKeys(producer);
	const track = producer
		.subscribe(
			withMax({
				delay: { max: null },
				ranges: [
					{ start: 0n, end: 0n },
					{ start: 3n, end: 3n },
				],
			}),
		)
		.ordered();
	for (const key of [0n, 1n]) hooks.createEmpty(producer, key).finish();
	expect(track.tryNextGroup()?.start).toBe(0n);
	expect(track.tryNextGroup()).toBeUndefined();

	track.update(withMax({ delay: { max: null }, ranges: [{ start: 0n, end: 3n }] }));
	expect(track.tryNextGroup()?.start).toBe(1n);
	track.close();
	producer.finish();
	producer.close();
});

// Mirrors the Rust `a_live_join_on_an_empty_track_survives_its_first_group_leaving`.
test("a live join waits for the first group", () => {
	const empty = hooks.pendingTrack("test");
	const live = empty.subscribe(LATEST);
	expect(live.tryRecvGroup()).toBeUndefined();
	hooks.createEmpty(empty, 7n).finish();
	hooks.createEmpty(empty, 6n).finish();
	// Resolved at the first group to arrive: group 6 sits below where it started.
	expect([live.tryRecvGroup()?.start, live.tryRecvGroup()]).toEqual([7n, undefined]);
	hooks.createEmpty(empty, 8n).finish();
	expect([live.tryRecvGroup()?.start, live.tryRecvGroup()]).toEqual([8n, undefined]);
});

test("a time range reads the groups containing its times, by their starts", () => {
	const producer = new TrackProducer("test", {});
	producer.accept({ timescale: Timescale.MILLI, maxAge: null });
	const start = (key: bigint) => {
		const group = hooks.createEmpty(producer, key);
		group.writeFrame(textFrame(`${key}`, Timestamp.fromMillis(Number(key))));
		return group;
	};
	for (const key of [0n, 1000n, 2000n]) start(key).finish();
	const reader = producer.subscribe(
		withMax({
			delay: { max: null },
			ranges: [{ start: 1500n, end: 3500n }],
		}),
	);
	const read = () => {
		const got: bigint[] = [];
		for (let group = reader.tryRecvGroup(); group; group = reader.tryRecvGroup()) got.push(group.start);
		return got;
	};
	// Group 1000 contains 1500, and a group may still start inside the end.
	expect(read()).toEqual([2000n, 1000n]);
	// A group's key is its start, so the end places it before any frame arrives.
	hooks.createEmpty(producer, 3000n);
	expect(read()).toEqual([3000n]);
	hooks.createEmpty(producer, 4000n);
	expect(read()).toEqual([]);
	expect(hooks.servingEnd(reader)).toBe(3501n);
});

// Every group `reader` can take now, in delivery order.
function readable(reader: ReturnType<TrackProducer["subscribe"]>): bigint[] {
	const got: bigint[] = [];
	for (let group = reader.tryRecvGroup(); group; group = reader.tryRecvGroup()) got.push(group.start);
	return got;
}

// A timed track of 500 ms groups starting at 0 through 5 s, each presenting at its start.
function halfSecondGroups(): TrackProducer {
	const producer = new TrackProducer("test", {});
	producer.accept({ timescale: Timescale.MILLI, maxAge: null });
	for (let n = 0n; n <= 10n; n++) appendHalfSecond(producer, n);
	return producer;
}

// A finished track of `count` one-frame groups, a second apart.
function history(count: number): TrackProducer {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	for (let n = 0; n < count; n++) stampGroup(producer, BigInt(n), n * 1000);
	return producer;
}

const LATEST: Subscription = { ranges: [LATEST_RANGE] };
const readFrom = (start: bigint, end?: bigint) =>
	withMax({ delay: { max: null }, order: "ascending", ranges: [end === undefined ? { start } : { start, end }] });

// Joining at the live edge copies the group it reads, not the history below it, however many join.
test("a latest-only join mirrors only the latest group", () => {
	const producer = history(256);
	const prototype: GroupProducer = Object.getPrototypeOf(hooks.createEmpty(producer, 256n));
	const mirror = spyOn(prototype, "mirror");
	try {
		const readers = Array.from({ length: 8 }, () => producer.subscribe(LATEST));
		// The first reader included, though it finds no group observed yet.
		expect(mirror.mock.calls.filter(([options]) => options?.frames !== false).length).toBe(8);
		for (const reader of readers) expect(hooks.latestKey(reader)).toBe(256n);
	} finally {
		mirror.mockRestore();
	}
	producer.close();
});

test("a local latest join ignores a bounded reader's drained feed", () => {
	const producer = new TrackProducer("test", { maxAge: null });
	for (let key = 0n; key < 4n; key++) putGroup(producer, key);
	const bounded = producer.subscribe({ ranges: [{ start: 0n, end: 4n, order: "ascending" }] }).ordered();
	const latest = producer.subscribe({ ranges: [LATEST_RANGE] }).ordered();
	try {
		expect(drainOrdered(bounded)).toEqual([0n, 1n, 2n, 3n]);
		expect(drainOrdered(latest)).toEqual([3n]);
	} finally {
		bounded.close();
		latest.close();
		producer.close();
	}
});

test("a received open group inside deferred history has only one reader", async () => {
	const clock = manualTime(0);
	const producer = receivedTrack();
	putGroup(producer, 0n);
	const middle = hooks.createEmpty(producer, 1n);
	putGroup(producer, 2n);
	const reader = producer.subscribe(readFrom(0n));
	try {
		expect(drainGroups(reader)).toEqual([0n, 1n, 2n]);
		expect(middle.demand().wanted.peek()).toBe(true);
		reader.close();
		await clock.advanceTo(0);
		expect(middle.demand().wanted.peek()).toBe(false);
	} finally {
		reader.close();
		producer.close();
	}
});

test("a latest-only reader that widens reads the history it joined with", () => {
	const producer = history(4);
	const reader = producer.subscribe(LATEST);
	expect(readable(reader)).toEqual([3n]);
	// A late group lands among the ones held from before the join.
	stampGroup(producer, 5n, 5000);
	stampGroup(producer, 4n, 4000);
	expect(readable(reader)).toEqual([5n, 4n]);

	reader.update(readFrom(1n));
	expect(readable(reader)).toEqual([1n, 2n]);
	reader.update(readFrom(0n));
	expect(readable(reader)).toEqual([0n]);
	producer.finish();
	producer.close();
	expect(readable(reader)).toEqual([]);
});

// A live join asked for later starts at the edge known then, not at the one the reader subscribed at.
test("a history reader that narrows to a live join skips the backlog", () => {
	const producer = history(4);
	const reader = producer.subscribe(readFrom(0n));
	expect(readable(reader)).toEqual([0n, 1n, 2n, 3n]);
	for (let n = 4n; n < 10n; n++) stampGroup(producer, n, Number(n) * 1000);
	reader.update(within(500));
	// Group 8 reaches the start of 9.
	expect(readable(reader)).toEqual([9n, 8n]);
	stampGroup(producer, 10n, 10_000);
	stampGroup(producer, 11n, 11_000);
	expect(readable(reader)).toEqual([11n, 10n]);
	producer.finish();
	producer.close();
});

test("a latest-only reader that widens after a clean close reads the history", () => {
	const producer = history(3);
	const reader = producer.subscribe(LATEST);
	producer.finish();
	producer.close();
	reader.update(readFrom(0n));
	expect(readable(reader)).toEqual([0n, 1n, 2n]);
	reader.close();
	reader.update(readFrom(0n, 9n));
	expect(readable(reader)).toEqual([]);
});

// A join gives up what its budget leaves behind without copying it, and a wider budget still offers it.
test.each(["ascending", "descending"] as const)("a widened budget reads what the join gave up (%s)", (order) => {
	const producer = history(6);
	const live = (max: number): Subscription => ({
		ranges: [{ order, start: { live: { min: Duration.ZERO, max: Duration.millis(max) } } }],
	});
	const sorted = (keys: bigint[]) => (order === "ascending" ? keys : keys.reverse());
	const reader = producer.subscribe(live(1500));
	const sibling = producer.subscribe(live(1500));
	expect(readable(reader)).toEqual(sorted([3n, 4n, 5n]));
	reader.update(live(3500));
	expect(readable(reader)).toEqual(sorted([1n, 2n]));
	reader.update(readFrom(0n));
	expect(readable(reader)).toEqual([0n]);
	// Giving a group up closes no other reader's view of it.
	expect(readable(sibling)).toEqual(sorted([3n, 4n, 5n]));
	sibling.update(readFrom(0n));
	expect(readable(sibling)).toEqual([0n, 1n, 2n]);
	producer.close();
});

// Giving up what a join reads leaves the groups held below it for a later range.
test("a range added below a placed join reads the history held there", () => {
	const producer = history(6);
	const reader = producer.subscribe({
		ranges: [{ start: { live: { min: Duration.ZERO, max: Duration.millis(1500) } } }],
		placed: new Map([[0, 1n]]),
	});
	expect(readable(reader).sort()).toEqual([3n, 4n, 5n]);
	reader.update(readFrom(0n));
	expect(readable(reader)).toEqual([0n, 1n, 2n]);
	producer.close();
});

// What the cache reclaimed since the join is gone for a widening too.
test("a latest-only reader that widens past an eviction reads only what is still held", async () => {
	const clock = manualTime(0);
	const producer = history(3);
	const reader = producer.subscribe(LATEST);
	await clock.advanceTo(CACHE_WINDOW_MS + SWEEP_LAG_MS);
	reader.update(readFrom(0n));
	expect(readable(reader)).toEqual([2n]);
	producer.close();
});

// An ordered read never goes back below the group it returned, so widening offers it nothing there.
test("an ordered latest-only reader that widens keeps its place", () => {
	const producer = history(3);
	const reader = producer.subscribe(LATEST).ordered();
	expect(reader.tryNextItem()).toMatchObject({ kind: "group", group: { start: 2n } });
	reader.update(readFrom(0n));
	expect(reader.tryNextItem()).toBeUndefined();
	stampGroup(producer, 3n, 3000);
	expect(reader.tryNextItem()).toMatchObject({ kind: "group", group: { start: 3n } });
	producer.close();
});

// The held group 0 may contain time 5, so an ordered read waits for that start to be placed even
// once the track's max age would give up on a group arriving there.
test("a group cached before the join may still contain a waiting time start", () => {
	const clock = manualTime(0);
	const producer = receivedTrack({ timescale: Timescale.MILLI, maxAge: Duration.millis(100) });
	stampGroup(producer, 0n, 0);
	stampGroup(producer, 20n, 20);
	clock.set(200);
	const reader = producer.subscribe({ ranges: [{ start: 5n, end: 5n }, { start: 20n }] }).ordered();
	expect(reader.tryNextGroup()).toBeUndefined();
	hooks.skipTrackGroups(producer, 1n, 20n);
	expect(reader.tryNextGroup()?.start).toBe(20n);
	producer.close();
});

// Append the `n`th 500 ms group, starting and presenting at `n` half seconds.
function appendHalfSecond(producer: TrackProducer, n: bigint): void {
	const group = hooks.createEmpty(producer, n * 500n);
	group.writeFrame(textFrame(`${n}`, Timestamp.fromMillis(Number(n) * 500)));
	group.finish();
}

// The starts of the 500 ms groups `from` through `to`, in milliseconds.
function halfSeconds(from: number, to: number): bigint[] {
	return Array.from({ length: to - from + 1 }, (_, n) => BigInt((from + n) * 500));
}

// Mirrors the Rust `a_live_join_reaches_back_by_its_max_age`.
test("a live join reaches back by its max age", () => {
	const producer = halfSecondGroups();
	const reader = producer.subscribe(within(2000));
	// The newest frame presents at 5 s, so the group reaching 3 s is the oldest within it.
	expect(readable(reader)).toEqual(halfSeconds(6, 10).reverse());
	appendHalfSecond(producer, 11n);
	expect(readable(reader)).toEqual([5500n]);
});

// Mirrors the Rust `an_update_reaches_a_join_not_yet_started`.
test("a max age update reaches a live join not yet started", () => {
	const producer = new TrackProducer("test", {});
	producer.accept({ timescale: Timescale.MILLI, maxAge: null });
	const reader = hooks.serves(producer.subscribe(within(1000)));
	expect(readable(reader)).toEqual([]);
	reader.update(within(2000));
	for (let n = 0n; n <= 10n; n++) appendHalfSecond(producer, n);
	expect(readable(reader)).toEqual(halfSeconds(6, 10).reverse());
});

// A live join with a zero max age joins at the latest group, one with none at the oldest, as a range
// with no start and one from time 0 do. `min` changes none of it. Mirrors the Rust
// `a_live_join_starts_by_its_max_age_alone`.
test("a live join starts by its max age alone", () => {
	const producer = halfSecondGroups();
	const all = halfSeconds(0, 10).reverse();
	for (const min of [null, Duration.ZERO, Duration.secs(1), Duration.secs(60)]) {
		const reach = (max: Duration | null) =>
			readable(producer.subscribe({ ranges: [{ start: { live: { min, max } } }] }));
		expect([min, reach(Duration.ZERO)]).toEqual([min, [5000n]]);
		expect([min, reach(Duration.secs(1))]).toEqual([min, [5000n, 4500n, 4000n]]);
		expect([min, reach(null)]).toEqual([min, all]);
	}
	// The default joins at the latest group.
	expect(readable(producer.subscribe())).toEqual([5000n]);
	for (const range of [{}, { start: 0n }]) expect(readable(producer.subscribe({ ranges: [range] }))).toEqual(all);
	expect(readable(producer.subscribe({ ranges: [{ start: 4500n }] }))).toEqual([5000n, 4500n]);
});

// A join's end bounds which groups it delivers, not what ages them: its max age is still measured from
// the live edge, while a range starting at a time never expires under it. Mirrors the Rust
// `a_live_join_ends_where_its_range_says`.
test("a live join ends where its range says", () => {
	const producer = halfSecondGroups();
	const reach = (max: Duration, end: bigint) =>
		readable(producer.subscribe({ ranges: [{ start: { live: { min: null, max } }, end }] }));
	// 1 s behind the edge at 5000.
	expect(reach(Duration.secs(1), 4000n)).toEqual([4000n]);
	expect(reach(Duration.secs(1), 500n)).toEqual([]);
	// History only ends there.
	expect(readable(producer.subscribe({ ranges: [{ start: 1000n, end: 2000n }] }))).toEqual([2000n, 1500n, 1000n]);
	expect(readable(producer.subscribe({ ranges: [{ end: 1000n }] }))).toEqual([1000n, 500n, 0n]);
	// The latest group is past the end.
	expect(reach(Duration.ZERO, 1000n)).toEqual([]);
});

// A copy whose wire keys groups by sequence measures the reach back by where each group's first frame
// presented, not by its key. Mirrors the Rust `a_sequence_keyed_copy_reaches_back_by_first_frames`.
test("a sequence-keyed copy reaches back by first frames", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	hooks.startsAtKeys(producer);
	for (let key = 0n; key < 10n; key++) putGroup(producer, key, Number(key) * 500);
	expect(readable(producer.subscribe(within(2000)))).toEqual([9n, 8n, 7n, 6n, 5n]);
	expect(readable(producer.subscribe(within(60_000)))).toHaveLength(10);
	producer.close();
});

// A live join measures the live edge from a tail's newest frame, though the tail's first frame is
// unknown. Mirrors the Rust `TrackState::live_edge`.
test("a live join measures its edge from a tail", () => {
	manualTime(10_000);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	// Keys by sequence, so the join places by first frames against the edge.
	hooks.startsAtKeys(producer);
	putGroup(producer, 0n, 0);
	putGroup(producer, 1n, 1000);
	const tail = hooks.receiveGroup(producer, { start: 2n, offset: 1 });
	tail.writeFrame(textFrame("edge", Timestamp.fromMillis(2000)));
	const reader = producer.subscribe(within(500));
	// Group 0 reaches only group 1's first frame, a second behind the tail's 2 s.
	expect(readable(reader)).toEqual([2n, 1n]);
	reader.close();
	tail.finish();
	producer.close();
});

test("a live join reaches back by a max rounded up, at any timestamp the track accepts", () => {
	const producer = new TrackProducer("test", {});
	producer.accept({ timescale: Timescale.MILLI, maxAge: null });
	// Past what microseconds can hold as a safe number.
	const base = 10_000_000_000_000;
	const starts = [0, 1, 2, 3].map((offset) => BigInt(base + offset));
	for (const start of starts) {
		const group = hooks.createEmpty(producer, start);
		group.writeFrame(textFrame(`${start}`, Timestamp.fromMillis(Number(start))));
		group.finish();
	}
	// 1.5 ms is held as 2, which the second group reaches but the first does not.
	const reader = producer.subscribe({
		ranges: [{ start: { live: { min: null, max: Duration.micros(1500) } } }],
	});
	expect(readable(reader)).toEqual(starts.slice(1).reverse());
});

test("a scale-less join reaches back by arrival", () => {
	const clock = manualTime(0);
	const producer = new TrackProducer("test", {});
	producer.accept({ maxAge: null });
	// Group N arrives N seconds in, and the join comes at 5 s.
	for (let key = 0n; key < 5n; key++) {
		const group = hooks.createEmpty(producer, key);
		group.writeFrame(textFrame(`${key}`, Timestamp.unscaled(key)));
		group.finish();
		clock.set(Number(key + 1n) * 1000);
	}
	expect(readable(producer.subscribe(within(2500)))).toEqual([4n, 3n, 2n]);
	expect(readable(producer.subscribe(within(10_000)))).toEqual([4n, 3n, 2n, 1n, 0n]);
	producer.close();
});

// A scale-less track's starts and ends are bare numbers, never milliseconds, so groups whose
// starts jump age by arrival alone, anywhere in the key range, and a group finished whole waits
// for a successor. Groups are frameless, since no unscaled timestamp names a frame past 2^53-1.
// Mirrors the Rust `a_scale_less_track_ages_by_arrival_alone`.
test("a scale-less track ages by arrival alone", () => {
	const clock = manualTime(0);
	for (const [i, base] of [0n, 1n << 61n, 2n ** 64n - 30_001n].entries()) {
		clock.set(i * 1000);
		const producer = new TrackProducer("test", { maxAge: null });
		for (const offset of [0n, 10_000n, 20_000n]) {
			hooks.createEmpty(producer, base + offset).finishAt(base + offset + 1n);
		}
		const subscribe = () => producer.subscribe(withMax({ delay: { max: Duration.millis(5) } }));
		// All three arrived at once, so however far apart their starts, none is stale yet.
		expect(readable(subscribe())).toEqual([base + 20_000n, base + 10_000n, base]);
		// Their successors arrived a full budget ago, and the newest has none to age it.
		clock.set(i * 1000 + 10);
		expect(readable(subscribe())).toEqual([base + 20_000n]);
		producer.close();
	}
});

// Retiring a group written off at the bound keeps a lower group still buffered: it arrived after
// a newer one, so its own successor may be fresh. Mirrors the Rust
// `a_group_written_off_at_the_bound_keeps_a_fresh_lower_one_owed`.
test("a group written off at the bound keeps a fresh lower one buffered", () => {
	const clock = manualTime(0);
	const producer = new TrackProducer("test", { maxAge: Duration.millis(100) });
	const reader = producer.subscribe(withMax({ delay: { max: Duration.millis(100) } }));
	const write = (key: bigint) => {
		const group = hooks.createEmpty(producer, key);
		group.writeFrame(textFrame("x", Timestamp.unscaled(key)));
		group.finishAt(key + 1n);
	};
	write(3n);
	clock.set(140);
	write(2n);
	write(1n);
	// 2 went stale when 3 arrived a full budget ago, but 1's successor 2 arrived 10 ms ago.
	clock.set(150);
	expect(readable(reader)).toEqual([3n, 1n]);
	producer.close();
});

// A peek offers a group a widened budget re-offers, as the take hands it out, so a front picking
// across copies by peek sees it.
test("a peek offers a group a widened budget re-offers", () => {
	const clock = manualTime(0);
	const producer = new TrackProducer("test", { maxAge: Duration.millis(1000) });
	const reader = hooks.serves(producer.subscribe(withMax({ delay: { max: Duration.millis(5) } })));
	const write = (key: bigint) => {
		const group = hooks.createEmpty(producer, key);
		group.writeFrame(textFrame("x", Timestamp.unscaled(key)));
		group.finishAt(key + 1n);
	};
	write(7n);
	write(8n);
	expect(reader.tryRecvGroup()?.start).toBe(8n);
	clock.set(10);
	write(9n);
	// 7's successor arrived 10 ms ago, past the 5 ms budget: skipped, not given up.
	expect(readable(reader)).toEqual([9n]);
	reader.update(withMax({ delay: { max: Duration.millis(1000) } }));
	expect(hooks.peekGroup(reader, false)).toBe(7n);
	expect(readable(reader)).toEqual([7n]);
	producer.close();
});

// A read of disjoint ranges seeks past the cached groups between them in either Group Order, and
// keeps them for a widening.
test("an arrival read of disjoint ranges seeks past the groups between them", () => {
	for (const [order, expected] of [
		["descending", [8n, 7n, 2n, 1n, 0n]],
		["ascending", [0n, 1n, 2n, 7n, 8n]],
	] as const) {
		const producer = new TrackProducer("test", { maxAge: null });
		for (let key = 0n; key < 10n; key++) {
			const group = hooks.createEmpty(producer, key);
			group.writeFrame(textFrame("x", Timestamp.unscaled(key)));
			group.finishAt(key + 1n);
		}
		const ranges = [
			{ start: 0n, end: 2n },
			{ start: 7n, end: 8n },
		];
		const reader = producer.subscribe(withMax({ delay: { max: null }, order, ranges }));
		expect(hooks.peekGroup(reader, false)).toBe(expected[0]);
		expect(readable(reader)).toEqual([...expected]);
		reader.update(withMax({ delay: { max: null }, order, ranges: [{ start: 0n, end: 9n }] }));
		expect(readable(reader).sort()).toEqual([3n, 4n, 5n, 6n, 9n]);
		producer.close();
	}
});

// A time start resolves on keys alone: groups opened before their first frames, below a
// reached end, are read from the one containing it. Mirrors the Rust `a_time_start_needs_no_frame`.
test("a time start resolves on keys alone, before any group's first frame", () => {
	for (const order of ["ascending", "descending"] as const) {
		const producer = new TrackProducer("test", {});
		producer.accept({ timescale: Timescale.MILLI, maxAge: null });
		for (const key of [0n, 1000n, 2000n]) hooks.createEmpty(producer, key);
		producer.finishAt({ group: 3000n, frame: 0 });
		const subscription = withMax({ delay: { max: null }, order, ranges: [{ start: 1500n }] });
		const reader = producer.subscribe(subscription);
		const ordered = producer.subscribe(subscription).ordered();
		const got: bigint[] = [];
		for (let group = reader.tryRecvGroup(); group; group = reader.tryRecvGroup()) got.push(group.start);
		expect(got.sort()).toEqual([1000n, 2000n]);
		const inOrder: bigint[] = [];
		for (let group = ordered.tryNextGroup(); group; group = ordered.tryNextGroup()) inOrder.push(group.start);
		expect(inOrder).toEqual([1000n, 2000n]);
	}
});

// A whole group's span runs from its start to its End: a time inside it starts at that group, and
// a time in the pause past it belongs to no group, so a time start there starts at the next group,
// even before that group exists, and a time end there stops after the whole group. A group with no
// End spans up to the next start. Mirrors the Rust `time_anchors_resolve_against_group_spans`.
test("time anchors resolve against group spans", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const append = (start: number, end?: bigint) => {
		const group = hooks.appendEmpty(producer, Timestamp.fromMillis(start));
		group.writeFrame(textFrame("x", Timestamp.fromMillis(start)));
		if (end === undefined) group.finish();
		else group.finishAt(end);
	};
	const from = (start: bigint, end?: bigint) =>
		producer.subscribe(withMax({ delay: { max: null }, ranges: [end === undefined ? { start } : { start, end }] }));
	append(0, 1000n);
	append(1000, 1400n);

	const inside = from(1200n);
	const paused = from(1700n);
	const atEnd = from(1400n);
	const holdings = hooks.subscriberHoldings(inside);
	expect(holdings.containing(1200n, NO_MAX_DELAY)).toEqual({ at: 1000n });
	expect(holdings.containing(1700n, NO_MAX_DELAY)).toEqual({ at: 1400n });
	expect(holdings.containing(1400n, NO_MAX_DELAY)).toEqual({ at: 1400n });
	// Its own start names a group whatever its End.
	expect(holdings.containing(1000n, NO_MAX_DELAY)).toEqual({ at: 1000n });
	expect(drainGroups(inside)).toEqual([1000n]);
	expect(drainGroups(paused)).toEqual([]);
	expect(drainGroups(atEnd)).toEqual([]);

	append(2000);
	expect(drainGroups(inside)).toEqual([2000n]);
	expect(drainGroups(paused)).toEqual([2000n]);
	expect(drainGroups(atEnd)).toEqual([2000n]);
	expect(drainGroups(from(0n, 1700n))).toEqual([1000n, 0n]);
	// 2000 has no End, so it spans up to the next start.
	expect(holdings.containing(2500n, NO_MAX_DELAY)).toEqual({ at: 2000n });
	producer.close();
});

// A lite-07 copy holding a whole group places a time inside its span from that group alone, with
// no successor, since its GROUP_END gave up the starts there. A time past its End waits until the
// publisher skips the pause up to it, then starts at that End. Mirrors the Rust
// `a_received_copy_places_a_time_from_a_whole_groups_span`.
test("a received copy places a time from a whole group's span", () => {
	const producer = receivedTrack({ timescale: Timescale.MILLI });
	const group = hooks.createEmpty(producer, 1000n);
	group.writeFrame(textFrame("x", Timestamp.fromMillis(1000)));
	group.finishAt(1400n);
	hooks.skipTrackGroups(producer, 1001n, 1400n);
	const paused = producer.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 1700n }] }));
	const holdings = hooks.subscriberHoldings(paused);
	expect(holdings.containing(1300n, NO_MAX_DELAY)).toEqual({ at: 1000n });
	expect(holdings.containing(1700n, NO_MAX_DELAY)).toBe("unknown");
	expect(drainGroups(paused)).toEqual([]);

	// The publisher's skip proves the pause empty.
	hooks.skipTrackGroups(producer, 1400n, 2000n);
	expect(holdings.containing(1700n, NO_MAX_DELAY)).toEqual({ at: 1400n });
	putGroup(producer, 2000n, 2000);
	expect(drainGroups(paused)).toEqual([2000n]);
	producer.close();
});

// Expiry may forget the skip a GROUP_END recorded while the group stays held: its End alone still
// proves a time inside the span. Mirrors the end of the Rust
// `a_received_copy_places_a_time_from_a_whole_groups_span`.
test("a received copy places a time from a whole group's End once its skip is gone", () => {
	const producer = receivedTrack({ timescale: Timescale.MILLI });
	const group = hooks.createEmpty(producer, 1000n);
	group.writeFrame(textFrame("x", Timestamp.fromMillis(1000)));
	group.finishAt(1400n);
	const reader = producer.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 1300n }] }));
	const holdings = hooks.subscriberHoldings(reader);
	expect(holdings.containing(1300n, NO_MAX_DELAY)).toEqual({ at: 1000n });
	expect(holdings.containing(1700n, NO_MAX_DELAY)).toBe("unknown");
	expect(drainGroups(reader)).toEqual([1000n]);
	producer.close();
});

// A drop inside a time end is reported, and one past it is not: the end settles by key.
test("a drop a time end covers is reported", () => {
	const producer = new TrackProducer("test", {});
	producer.accept({ timescale: Timescale.MILLI });
	const zero = hooks.createEmpty(producer, 0n);
	const reader = producer.subscribe(
		withMax({
			delay: { max: null },
			order: "ascending",
			ranges: [{ start: 0n, end: 500n }],
		}),
	);
	expect(hooks.tryRecvGroup(reader, true)).toMatchObject({ kind: "group", group: { start: 0n } });
	hooks.dropTrackGroups(producer, 600n, 700n, { reason: "drop" });
	expect(hooks.tryRecvGroup(reader, true)).toEqual({ kind: "idle" });
	zero.writeFrame(textFrame("0", Timestamp.fromMillis(0)));
	hooks.dropTrackGroups(producer, 100n, 200n, { reason: "drop" });
	expect(hooks.tryRecvGroup(reader, true)).toEqual({ kind: "drop", start: 100n, end: 200n, reason: "drop" });
});

// A scale-less track's keys are bare units, so a time anchor reads them as they are. Mirrors the
// Rust `an_untimed_track_reads_time_anchors_as_keys`.
test("an untimed track reads time anchors as keys", () => {
	const untimed = new TrackProducer("test", {});
	untimed.accept({ maxAge: null });
	for (const key of [0n, 5n, 10n, 15n]) hooks.appendEmpty(untimed, Timestamp.unscaled(key)).finish();
	const reader = untimed.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 7n, end: 10n }] }));
	expect(readable(reader)).toEqual([10n, 5n]);
});

// A moq-transport frame's time is its Group ID, so its starts never rewind and index like any.
test("a moq-transport copy resolves a time anchor", () => {
	const producer = new TrackProducer("test", {});
	producer.accept({ timescale: Timescale.MILLI, maxAge: null, ietf: IetfVersion.DRAFT_18 });
	for (const key of [0n, 1000n, 2000n]) stampGroup(producer, key, Number(key));
	const reader = producer.subscribe(
		withMax({
			delay: { max: null },
			ranges: [{ start: 1500n }],
		}),
	);
	expect(readable(reader)).toEqual([2000n, 1000n]);
});

// Live joins fold into one under the widest max, one left out being zero, and `min` tells none apart.
test("live joins aggregate by their max alone", () => {
	const producer = new TrackProducer("test", {});
	const join = (min: Duration | null, max?: Duration): Range => ({ start: { live: { min, max } } });
	producer.subscribe({ ranges: [join(null)] });
	producer.subscribe({ ranges: [join(Duration.ZERO, Duration.millis(250))] });
	producer.subscribe({ ranges: [join(Duration.secs(9), Duration.millis(100))] });
	expect(producer.subscription.peek()?.ranges).toEqual([join(null, Duration.millis(250))]);
});

// A resume floor above the live edge must not hide the latest group from a reader that
// joins after it: on a quiet track that group may be the only one for a long time.
test("an unfloored subscriber clears a resume floor above the live edge", () => {
	const producer = new TrackProducer("test", {});
	producer.subscribe({ ranges: [{ start: 4n }] });
	producer.subscribe({ ranges: [{}] });
	expect(producer.subscription.peek()?.ranges).toEqual([{}]);
});

test("the producer aggregate is not clamped to the track's maxAge", () => {
	// The publisher applies its own, so a subscriber asking upstream before the info lands
	// asks for the same demand after it.
	const producer = new TrackProducer("test", {});
	const ranges = [{ start: { live: { min: null, max: Duration.millis(10_000) } } }];
	const track = producer.subscribe({ ranges });
	const before = producer.subscription.peek();

	producer.accept({ timescale: Timescale.MILLI, maxAge: Duration.millis(2_000) });

	expect(producer.subscription.peek()).toEqual(before);
	expect(producer.subscription.peek()?.ranges).toEqual(ranges);
	expect(track.subscription.peek()?.ranges).toEqual(ranges);
	// A local track uses no grace timer; a legacy received copy waits no longer than maxAge.
	expect(hooks.tailGrace(producer)).toBeUndefined();
	hooks.receiveTrack(producer);
	expect(hooks.tailGrace(producer)).toEqual(Duration.millis(2_000));
});

test("a null live max dominates when subscriptions combine", () => {
	const producer = new TrackProducer("test", {});
	const join = (max: Duration | null) => ({ ranges: [{ start: { live: { min: null, max } } }] });
	producer.subscribe(join(null));
	producer.subscribe(join(Duration.millis(250)));
	// The most tolerant subscriber wins the aggregate, so no limit dominates.
	expect(producer.subscription.peek()?.ranges).toEqual(join(null).ranges);
});

test("nextGroup skips late arrivals", async () => {
	const producer = new TrackProducer("test", {});
	const track = producer.subscribe().ordered();

	hooks.createEmpty(producer, 5n);

	const first = await track.nextGroup();
	expect(first?.start).toBe(5n);

	// Late arrivals with sequence <= last returned are skipped.
	hooks.createEmpty(producer, 3n);
	hooks.createEmpty(producer, 4n);
	hooks.createEmpty(producer, 7n);

	const next = await track.nextGroup();
	expect(next?.start).toBe(7n);
});

test("nextGroup returns buffered groups in sequence", async () => {
	const producer = hooks.pendingTrack("test");
	const track = producer.subscribe({ ranges: [{}] }).ordered();

	hooks.createEmpty(producer, 3n);
	hooks.createEmpty(producer, 5n);

	expect((await track.nextGroup())?.start).toBe(3n);
	expect((await track.nextGroup())?.start).toBe(5n);
});

// A group's age is where its content *ends*, not where it began. A long group whose tail
// is level with the live edge still owes the reader every frame in it, so judging it by
// its first timestamp would discard exactly the group being filled.
test("a long group is not stale while its tail reaches the edge", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(5000) });
	const sub = producer.subscribe(withMax({ order: "ascending", delay: { max: Duration.millis(500) } }));

	// Group 0 spans 0..2000ms; group 2000 starts there, where group 0 ends.
	const long = hooks.appendNext(producer);
	for (const ms of [0, 500, 1000, 1500, 1999]) {
		long.writeFrame({ payload: enc.encode(`${ms}`), timestamp: Timestamp.fromMillis(ms) });
	}
	long.finish();
	producer.writeFrame({ payload: enc.encode("edge"), timestamp: Timestamp.fromMillis(2000) });

	expect((await sub.recvGroup())?.start).toBe(0n);
	expect((await sub.recvGroup())?.start).toBe(2000n);
});

test("a long group is stale once its successor falls behind", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(5000) });
	const sub = hooks.serves(producer.subscribe(withMax({ order: "ascending", delay: { max: Duration.millis(500) } })));

	const long = hooks.appendNext(producer);
	for (const ms of [0, 500, 1000]) {
		long.writeFrame({ payload: enc.encode(`${ms}`), timestamp: Timestamp.fromMillis(ms) });
	}
	long.finish();
	// Group 0 reaches at most 3s (where group 3000 starts), a second behind the 4s edge and
	// so past the budget. A frame's duration is not on the wire, so group 0's own last
	// timestamp proves nothing about where it ends; only group 3000's start bounds it.
	producer.writeFrame({ payload: enc.encode("edge"), timestamp: Timestamp.fromMillis(3000) });
	producer.writeFrame({ payload: enc.encode("later"), timestamp: Timestamp.fromMillis(4000) });

	expect((await sub.recvGroup())?.start).toBe(3000n);
	expect((await sub.recvGroup())?.start).toBe(4000n);
});

// Datagrams are unordered by construction, so the sequence cursor carries them too: a

// The budget bounds only a wait: what landed since a reader joined is handed out however late, while a
// session sheds what its peer fell behind on. Mirrors the Rust
// `a_paused_reader_gets_every_group_that_landed_meanwhile` and
// `a_session_sheds_a_backlog_after_catching_up`.
test("a paused reader gets every group that landed meanwhile, on either cursor", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(5000) });
	const arrival = producer.subscribe();
	const ordered = producer.subscribe().ordered();
	const session = hooks.serves(producer.subscribe());

	for (const timestamp of [0, 1000, 2000]) {
		producer.writeFrame({ payload: enc.encode(`${timestamp}`), timestamp: Timestamp.fromMillis(timestamp) });
	}

	for (const start of [2000n, 1000n, 0n]) expect((await arrival.recvGroup())?.start).toBe(start);
	for (const start of [0n, 1000n, 2000n]) expect((await ordered.nextGroup())?.start).toBe(start);
	expect(drain(session)).toEqual([2000n]);

	// Joining now starts at the live edge: the backlog was already behind it.
	expect((await producer.subscribe().ordered().nextGroup())?.start).toBe(2000n);

	// Unless the budget spans it.
	const replay = producer.subscribe(withMax({ delay: { max: Duration.millis(30_000) } })).ordered();
	expect((await replay.nextGroup())?.start).toBe(0n);
	expect((await replay.nextGroup())?.start).toBe(1000n);
	expect((await replay.nextGroup())?.start).toBe(2000n);
});

// A frameless successor is not content, so the next started group bounds the group before
// it. That bound is sound: the frameless group's first frame is checked to start at or below
// the next group's, so the true reach can only be earlier.
test("a frameless successor leaves the next started group as the bound", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(5000) });
	// Any budget, so only media time judges: the wall clock barely moves here.
	const track = hooks.serves(producer.subscribe(withMax({ delay: { max: Duration.millis(500) } })));

	producer.writeFrame({ payload: enc.encode("0"), timestamp: Timestamp.fromMillis(0) });
	hooks.appendNext(producer); // group 1 stalls before its first frame
	producer.writeFrame({ payload: enc.encode("2"), timestamp: Timestamp.fromMillis(10_000) });
	producer.writeFrame({ payload: enc.encode("3"), timestamp: Timestamp.fromMillis(11_000) });

	// Groups 0 and 1 both reach at most group 10000's start, a second behind the edge: stale.
	expect(drain(track)).toEqual([11_000n, 10_000n]);
});

// Groups can arrive out of sequence order; the immediate successor bounds reach even when it
// arrived last.
test("a late-arriving successor bounds a group's reach", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(5000) });
	const track = hooks.serves(
		producer.subscribe(withMax({ order: "ascending", delay: { max: Duration.millis(500) } })),
	);

	for (const [key, ms] of [
		[0n, 0],
		[2n, 3000],
		[1n, 200],
	] as const) {
		const group = hooks.createEmpty(producer, key);
		group.writeFrame({ payload: enc.encode(`${ms}`), timestamp: Timestamp.fromMillis(ms) });
		group.finish();
	}

	// Group 0 reaches at most 200ms, where group 1 starts, so it is past the budget.
	// Group 1 reaches 3000ms, the edge itself.
	expect((await track.recvGroup())?.start).toBe(1n);
	expect((await track.recvGroup())?.start).toBe(2n);
});

// The ordered frame helpers ride the same cursor, so they see the same budget: a backlog that landed
// since the reader joined is drained in full, and one it joined behind is skipped.
test("ordered frame reads follow the budget", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(5000) });
	const ordered = producer.subscribe(withMax({ delay: { max: Duration.millis(5000) } })).ordered();

	for (const timestamp of [0, 1000, 2000]) {
		producer.writeFrame({ payload: enc.encode(`${timestamp}`), timestamp: Timestamp.fromMillis(timestamp) });
	}

	expect(await ordered.readFrame().then(frameText)).toBe("0");
	expect(await ordered.readFrame().then(frameText)).toBe("1000");
	expect(await ordered.readFrame().then(frameText)).toBe("2000");

	const live = producer.subscribe().ordered();
	expect(await live.readFrame().then(frameText)).toBe("2000");
});

// What an ordered frame read returns until it would wait or ends, as `group.frame`. A read left
// waiting is returned too, since it still takes the next frame.
async function orderedFrames(clock: Manual, ordered: Ordered, pending = ordered.readFrame()) {
	const frames: string[] = [];
	for (let read = pending; ; read = ordered.readFrame()) {
		if (!(await settlesWithin(read, clock))) return { frames, pending: read };
		const next = await read.catch((err: Error) => err);
		if (!next) return { frames: [...frames, "end"] };
		if (next instanceof Error) return { frames: [...frames, next.message] };
		frames.push(`${next.group}.${next.frame}`);
	}
}

// A group left open holding `count` frames.
function framed(producer: TrackProducer, key: bigint, count: number): GroupProducer {
	const group = hooks.createEmpty(producer, key);
	for (let i = 0; i < count; i++) group.writeFrame(textFrame("x", Timestamp.unscaled(key)));
	return group;
}

// Mirrors the Rust `ordered_frames_read_across_groups`.
test("ordered frame reads return every frame across groups", async () => {
	const clock = manual();
	const producer = new TrackProducer("test", { maxAge: null });
	const ordered = producer.subscribe(within(30_000)).ordered();
	framed(producer, 0n, 3).finish();
	framed(producer, 1n, 0).finish();
	framed(producer, 2n, 1).finish();
	framed(producer, 5n, 2).finish();
	const { frames, pending } = await orderedFrames(clock, ordered);
	expect(frames).toEqual(["0.0", "0.1", "0.2", "2.0", "5.0", "5.1"]);
	producer.finish();
	producer.close();
	expect(await orderedFrames(clock, ordered, pending)).toEqual({ frames: ["end"] });
});

// Mirrors the Rust `ordered_frames_pass_a_group_that_ends_early`.
test.each(["superseded", "evicted", "aborted"] as const)(
	"ordered frame reads pass a group %s mid-read",
	async (end) => {
		const clock = manual();
		const producer = new TrackProducer("test", { maxAge: null });
		// Only the budget of a default subscription gives up on a group as soon as it is superseded.
		const options = end === "superseded" ? undefined : within(CACHE_WINDOW_MS * 10);
		const ordered = producer.subscribe(options).ordered();
		const strict = producer.subscribe(options).ordered();

		const open = framed(producer, 0n, 1);
		const group = defined(await strict.nextGroup());
		expect(await group.readFrame()).toBeDefined();
		expect((await ordered.readFrame())?.group).toBe(0n);
		if (end === "evicted") {
			// Unread, so the eviction loses it.
			open.writeFrame(textFrame("x", Timestamp.unscaled(0n)));
			framed(producer, 1n, 2).finish();
			await clock.advance(Duration.millis(CACHE_WINDOW_MS + SWEEP_LAG_MS + 200));
			framed(producer, 2n, 2).finish();
		} else {
			const pending = ordered.readFrame();
			expect(await settlesWithin(pending, clock)).toBe(false);
			if (end === "aborted") open.abort();
			framed(producer, 2n, 2).finish();
			expect(await pending).toMatchObject({ group: 2n, frame: 0 });
		}

		const code = { superseded: StreamCode.Old, evicted: StreamCode.Evicted, aborted: StreamCode.Cancel }[end];
		await expect(group.readFrame()).rejects.toMatchObject({ code });
		const { frames } = await orderedFrames(clock, ordered);
		expect(frames).toEqual(end === "evicted" ? ["2.0", "2.1"] : ["2.1"]);
		producer.close();
	},
);

// Mirrors the Rust `ordered_frames_drain_finished_groups_before_an_abort`.
test("ordered frame reads drain finished groups before a track's abort", async () => {
	const clock = manual();
	const producer = new TrackProducer("test", { maxAge: null });
	const ordered = producer.subscribe(within(30_000)).ordered();
	framed(producer, 0n, 1);
	const { frames, pending } = await orderedFrames(clock, ordered);
	expect(frames).toEqual(["0.0"]);
	framed(producer, 1n, 2).finish();
	hooks.abortTrack(producer, new Error("boom"));
	expect(await orderedFrames(clock, ordered, pending)).toEqual({ frames: ["1.0", "1.1", "boom"] });
	expect(await orderedFrames(clock, ordered)).toEqual({ frames: ["boom"] });
});

// A caller that stops waiting on a read keeps its promise, which still takes the next frame, and
// closing the reader ends one left waiting.
test("an ordered frame read left waiting takes the next frame", async () => {
	const clock = manual();
	const producer = new TrackProducer("test", { maxAge: null });
	const ordered = producer.subscribe(within(30_000)).ordered();
	const open = framed(producer, 0n, 1);
	const first = await orderedFrames(clock, ordered);
	expect(first.frames).toEqual(["0.0"]);
	open.writeFrame(textFrame("x", Timestamp.unscaled(0n)));
	const second = await orderedFrames(clock, ordered, first.pending);
	expect(second.frames).toEqual(["0.1"]);
	ordered.close();
	expect(await second.pending).toBeUndefined();
	producer.close();
});

// Interleaving a group take with the frame helpers is still one cursor: a take that
// moves past the group the frame helpers were draining abandons it, so a later frame
// read never runs backwards.
for (const take of ["nextGroup", "tryNextGroup"] as const) {
	test(`${take} abandons the frame helpers' group when it passes it`, async () => {
		const producer = hooks.pendingTrack("test");
		const track = producer.subscribe({ ranges: [{}] }).ordered();

		const zero = hooks.createEmpty(producer, 0n);
		zero.writeFrame(textFrame("0.0", Timestamp.fromMillis(Number(zero.start))));
		zero.writeFrame(textFrame("0.1", Timestamp.fromMillis(Number(zero.start))));
		zero.finish();

		const one = hooks.createEmpty(producer, 1n);
		one.writeFrame(textFrame("1.0", Timestamp.fromMillis(Number(one.start))));
		one.finish();

		const two = hooks.createEmpty(producer, 2n);
		two.writeFrame(textFrame("2.0", Timestamp.fromMillis(Number(two.start))));
		two.finish();

		// The frame path enters group 0; a direct take then claims group 1.
		expect((await track.readFrame())?.group).toBe(0n);
		expect((await track[take]())?.start).toBe(1n);

		// The frame path must not resume group 0 behind the cursor: it continues at 2.
		const next = await track.readFrame();
		expect(next?.group).toBe(2n);
		expect(dec.decode(next?.payload)).toBe("2.0");
	});
}

// The frame helpers ride the same sequence cursor as nextGroup: a lower group arriving
// after a higher one was read is skipped, never fed to the caller backwards.
test("ordered frame reads skip a late lower-sequence group", async () => {
	const producer = hooks.pendingTrack("test");
	const track = producer.subscribe({ ranges: [{}] }).ordered();

	const five = hooks.createEmpty(producer, 5n);
	five.writeFrame(textFrame("five", Timestamp.fromMillis(5)));
	five.finish();
	expect(await track.readFrame().then(frameText)).toBe("five");

	const three = hooks.createEmpty(producer, 3n);
	three.writeFrame(textFrame("three", Timestamp.fromMillis(3)));
	three.finish();

	const six = hooks.createEmpty(producer, 6n);
	six.writeFrame(textFrame("six", Timestamp.fromMillis(6)));
	six.finish();

	expect(await track.readFrame().then(frameText)).toBe("six");
});

test("zero latency takes the latest group when ages are equal", async () => {
	manualTime(10_000);
	const producer = new TrackProducer("test", {
		timescale: Timescale.MILLI,
		maxAge: Duration.millis(5000),
	});
	const track = producer.subscribe();
	appendFrozen(producer, "old");
	appendFrozen(producer, "new");

	expect((await track.recvGroup())?.start).toBe(1n);
});

test("the default joins live under a zero max, and history sets no limit", async () => {
	const latest = { start: { live: { min: Duration.ZERO, max: Duration.ZERO } } };
	expect(Subscription.default()).toEqual({ ranges: [latest] });

	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(5000) });
	const explicit = producer.subscribe(Subscription.default());
	const implicit = producer.subscribe();
	const bare = producer.subscribe({});
	for (const timestamp of [0, 1000, 2000]) {
		producer.writeFrame({ payload: enc.encode(`${timestamp}`), timestamp: Timestamp.fromMillis(timestamp) });
	}

	// Each spelling of the default keeps only the newest group.
	expect((await explicit.recvGroup())?.start).toBe(2000n);
	expect((await implicit.recvGroup())?.start).toBe(2000n);
	expect((await bare.recvGroup())?.start).toBe(2000n);
	expect(producer.subscription.peek()?.ranges).toEqual([latest]);
	expect(hooks.tailGrace(producer)).toBeUndefined();
	hooks.receiveTrack(producer);
	expect(hooks.tailGrace(producer)).toEqual(GRACE);

	// History leaves the publisher's max age as the only bound.
	const unlimited = producer.subscribe({ ranges: [{}] });
	for (const key of [2000n, 1000n, 0n]) expect((await unlimited.recvGroup())?.start).toBe(key);
	expect(hooks.tailGrace(producer)).toEqual(Duration.millis(5000));
	producer.finish();
	producer.close();
});

test("latency budget admits groups within its presentation-time window", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(5000) });
	const track = producer.subscribe(withMax({ order: "ascending", delay: { max: Duration.millis(1500) } }));

	for (const timestamp of [0, 1000, 2000]) {
		producer.writeFrame({ payload: enc.encode(`${timestamp}`), timestamp: Timestamp.fromMillis(timestamp) });
	}

	// Group 0 reaches 1s, only 1s behind the 2s edge, so a 1.5s budget still admits it.
	expect((await track.recvGroup())?.start).toBe(0n);
	expect((await track.recvGroup())?.start).toBe(1000n);
	expect((await track.recvGroup())?.start).toBe(2000n);
});

test("a late lower group within the budget is delivered", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(30_000) });
	for (const [key, timestamp] of [
		[5n, 1000],
		[6n, 2000],
		[7n, 3000],
	] as const) {
		const group = hooks.createEmpty(producer, key);
		group.writeFrame({ payload: enc.encode(`${timestamp}`), timestamp: Timestamp.fromMillis(timestamp) });
		group.finish();
	}

	const track = producer.subscribe(withMax({ order: "ascending", delay: { max: Duration.millis(5000) } }));
	expect((await track.recvGroup())?.start).toBe(5n);
	expect((await track.recvGroup())?.start).toBe(6n);
	expect((await track.recvGroup())?.start).toBe(7n);

	// Arriving below everything already delivered is not what makes content stale: the
	// budget is the only gate, and this straggler's timestamp is within it. A consumer
	// that needs sequence order reorders (or drops) it itself.
	const late = hooks.createEmpty(producer, 4n);
	late.writeFrame({ payload: enc.encode("late"), timestamp: Timestamp.fromMillis(500) });
	late.finish();

	expect((await track.recvGroup())?.start).toBe(4n);
	producer.finish();
	producer.close();
	expect(await track.recvGroup()).toBeUndefined();
});

test("the ordered cursor sheds a stale backlog", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(30_000) });
	for (const timestamp of [0, 1000, 2000, 3000]) {
		producer.writeFrame({ payload: enc.encode(`${timestamp}`), timestamp: Timestamp.fromMillis(timestamp) });
	}

	// The whole backlog is already buffered, so no read ever blocks on it: without the
	// budget here the cursor would replay four seconds of history at 1x and stay behind.
	const live = producer.subscribe().ordered();
	expect((await live.nextGroup())?.start).toBe(3000n);

	// Only what is provably too old goes. Group 0 reaches 1s, a full 2s behind the 3s
	// edge; group 1000 reaches 2s and could still present inside a 1.5s budget.
	const bounded = producer.subscribe(withMax({ delay: { max: Duration.millis(1500) } })).ordered();
	expect((await bounded.nextGroup())?.start).toBe(1000n);
	expect((await bounded.nextGroup())?.start).toBe(2000n);
	expect((await bounded.nextGroup())?.start).toBe(3000n);

	// A budget spanning the history still bursts it in full, gap-free.
	const replay = producer.subscribe(withMax({ delay: { max: Duration.millis(30_000) } })).ordered();
	for (const key of [0n, 1000n, 2000n, 3000n]) {
		expect((await replay.nextGroup())?.start).toBe(key);
	}
});

test("the budget is clamped to the publisher's maxAge", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(1500) });
	const track = producer.subscribe(withMax({ order: "ascending", delay: { max: Duration.millis(60_000) } }));

	// Spaced so group 0's reach (2s) sits 2s behind the edge (4s): outside the
	// publisher's 1.5s window, inside the subscriber's requested minute.
	for (const timestamp of [0, 2000, 4000]) {
		producer.writeFrame({ payload: enc.encode(`${timestamp}`), timestamp: Timestamp.fromMillis(timestamp) });
	}

	// Asking to tolerate a minute cannot reach back past the publisher's maxAge, the same
	// clamp delivery applies.
	expect((await track.recvGroup())?.start).toBe(2000n);
});

// The stalled group needs no timestamp of its own: its reach is where its stamped
// successor begins, which the zero budget already puts out of range.
test("a stamped successor expires a group stalled before its first frame", async () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("test", {
		timescale: Timescale.MILLI,
		maxAge: Duration.millis(5000),
	});
	const track = producer.subscribe();
	hooks.appendNext(producer); // group 0 has no timestamp

	clock.set(11_000);
	producer.writeFrame({ payload: enc.encode("edge"), timestamp: Timestamp.fromMillis(1000) });
	producer.finish();
	producer.close();

	expect((await track.recvGroup())?.start).toBe(1000n);
	expect(track.recvGroup()).resolves.toBeUndefined();
});

test("real time reads a live stream without truncating it", async () => {
	// 2s GOPs produced one at a time and read as they arrive, at the default (zero)
	// budget. Taking the live edge must not shorten the group the reader is already on,
	// so every frame of every group arrives.
	//
	// The reader is parked at its group's end when the next one opens, because a group's
	// close and the next group's first frame are separate events. A zero budget gives up
	// there, and the group fails with Old since its producer never closed it, but only
	// after the reader took every frame.
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(60_000) });
	const track = producer.subscribe();

	let open = hooks.appendNext(producer);
	open.writeFrame({ payload: enc.encode("key"), timestamp: Timestamp.fromMillis(0) });
	open.writeFrame({ payload: enc.encode("tail"), timestamp: Timestamp.fromMillis(1900) });

	let reading = await track.recvGroup();
	const read: Array<[bigint, number]> = [];

	for (let n = 1; n < 5; n++) {
		if (!reading) throw new Error("missing live group");
		const key = reading.start;

		let frames = 0;
		while (reading.tryReadFrame()) frames++;
		read.push([key, frames]);

		// Parked at the end of the current group, with no close yet. Settled now, since it
		// fails before anything awaits it.
		const end = reading.readFrame().then(
			() => undefined,
			(err: unknown) => err,
		);

		// The next keyframe opens its group. The verdict is taken in this window, before
		// the previous group's close lands: give the parked read a real turn to run.
		const next = hooks.appendNext(producer);
		next.writeFrame({ payload: enc.encode("key"), timestamp: Timestamp.fromMillis(n * 2000) });
		await settle();
		open.finish();
		next.writeFrame({ payload: enc.encode("tail"), timestamp: Timestamp.fromMillis(n * 2000 + 1900) });

		expect(await end).toMatchObject({ code: StreamCode.Old });

		reading = await track.recvGroup();
		open = next;
	}

	expect(read).toEqual([
		[0n, 2],
		[1n, 2],
		[2n, 2],
		[3n, 2],
	]);
});

test("a budget is measured from the reader's position", async () => {
	// A 2s GOP with a 1s budget: the reader has drained to 1900ms when the next group
	// opens at 2000ms, so it is 100ms behind the live edge and well inside what it asked
	// for. A straggling frame of the old group must still reach it. Measuring from the
	// group's first frame instead makes the drift 2000ms, so a budget shorter than one
	// GOP would drop the tail of every GOP.
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(60_000) });
	const track = producer.subscribe(withMax({ delay: { max: Duration.millis(1000) } }));

	const open = hooks.appendNext(producer);
	open.writeFrame({ payload: enc.encode("key"), timestamp: Timestamp.fromMillis(0) });
	open.writeFrame({ payload: enc.encode("tail"), timestamp: Timestamp.fromMillis(1900) });

	const reading = await track.recvGroup();
	if (!reading) throw new Error("missing group");
	expect(reading.tryReadFrame()).toBeDefined();
	expect(reading.tryReadFrame()).toBeDefined();

	// Parked at 1900ms, then the next GOP opens 100ms ahead of it.
	const late = reading.readFrame();
	const next = hooks.appendNext(producer);
	next.writeFrame({ payload: enc.encode("key"), timestamp: Timestamp.fromMillis(2000) });
	await settle();

	// A straggler from the old group, still inside the budget.
	open.writeFrame({ payload: enc.encode("late"), timestamp: Timestamp.fromMillis(1950) });
	const frame = await late;
	expect(frame?.timestamp?.asMillis()).toBe(1950);
});

test("a handed-out group still expires while its first frame is stalled", async () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("test", {
		timescale: Timescale.MILLI,
		maxAge: Duration.millis(5000),
	});
	const track = producer.subscribe();
	hooks.appendNext(producer);

	const stalled = await track.recvGroup();
	expect(stalled?.start).toBe(0n);
	if (!stalled) throw new Error("missing stalled group");
	const pending = stalled.readFrame();
	const closed = stalled.closed;

	clock.set(11_000);
	producer.writeFrame({ payload: enc.encode("edge"), timestamp: Timestamp.fromMillis(1000) });

	// The producer never closed it, so even an empty prefix is not the group.
	await expect(pending).rejects.toMatchObject({ code: StreamCode.Old });
	expect(await closed).toMatchObject({ code: StreamCode.Old });
});

test("committing track info wakes a group newly past the publisher's maxAge", async () => {
	const producer = hooks.pendingTrack("test");
	// Joined before the first group, so it places at group 0 before the track's info is known.
	const track = producer.subscribe(latest(Duration.millis(10_000)));
	const source = hooks.appendNext(producer);
	source.writeFrame({ payload: enc.encode("old"), timestamp: Timestamp.fromMillis(0) });

	const group = await track.recvGroup();
	if (!group) throw new Error("missing group");
	expect((await group.readFrame())?.timestamp?.asMillis()).toBe(0);
	const waiting = group.readFrame();

	// Appended at the next keys: a timed start has no key before the track's timescale is known.
	appendAt(producer, 1_000, "edge");
	// A group beyond the edge, so group 0's reach (1s) is provably behind it: a group is
	// bounded by where its successor begins, so the successor alone never convicts it.
	appendAt(producer, 2_000, "later");
	await settle();
	producer.accept({ timescale: Timescale.MILLI, maxAge: Duration.millis(100) });

	await expect(waiting).rejects.toMatchObject({ code: StreamCode.Old });
});

test("a handed-out group reports its expiry to a writer racing it", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(5000) });
	const track = producer.subscribe();
	appendFrozen(producer, "old");

	const group = await track.recvGroup();
	if (!group) throw new Error("missing group");
	expect(await group.readFrame().then(frameText)).toBe("old");

	const write = new Promise<void>(() => {});
	const raced = race([write, group.expired]);
	appendFrozen(producer, "new");

	expect(await raced).toMatchObject({ code: StreamCode.Old, message: expect.stringContaining("max delay budget") });
	expect(group.expired.peek()).toMatchObject({ code: StreamCode.Old });
});

test("a frame still being written is judged against the budget", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(100) });
	const track = producer.subscribe(withMax({ delay: { max: Duration.millis(100) } }));
	// A copy received from past its first frame, never checked against its neighbors, so its
	// frames may run past where its successor starts.
	const source = hooks.receiveGroup(producer, { start: 0n, offset: 1 });
	source.writeFrame({ payload: enc.encode("old"), timestamp: Timestamp.fromMillis(0) });
	source.writeFrame({ payload: enc.encode("future"), timestamp: Timestamp.fromMillis(10_000) });

	const group = await track.recvGroup();
	if (!group) throw new Error("missing group");
	expect(await group.readFrame()).toBeDefined();
	const raced = race([new Promise<void>(() => {}), group.expired]);

	producer.writeFrame({ payload: enc.encode("edge"), timestamp: Timestamp.fromMillis(1_000) });
	// A group beyond the edge, so group 0's reach (1s) is provably behind it: a group is
	// bounded by where its successor begins, so the successor alone never convicts it.
	producer.writeFrame({ payload: enc.encode("later"), timestamp: Timestamp.fromMillis(2_000) });
	expect(await raced).toMatchObject({ code: StreamCode.Old });
});

// Mirrors the Rust `a_fully_read_group_still_reports_its_expiry`: a publisher still draining a
// group it read whole abandons the stream once the budget gives up on the group.
test("a fully read group still reports its expiry", async () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	try {
		const track = producer.subscribe(withMax({ delay: { max: Duration.millis(1000) } }));
		const source = hooks.appendNext(producer);
		source.writeFrame({ payload: enc.encode("a"), timestamp: Timestamp.fromMillis(0) });
		source.finish();

		const group = await track.recvGroup();
		if (!group) throw new Error("missing group");
		expect(await group.readFrame()).toBeDefined();
		expect(await group.readFrame()).toBeUndefined();
		expect(await group.closed).toBeNull();
		expect(group.expired.peek()).toBeUndefined();

		// Frozen media time, so only the wall clock since the successor arrived convicts it.
		appendFrozen(producer, "b");
		const raced = race([new Promise<void>(() => {}), group.expired]);
		await settle();
		clock.set(10_999);
		await settle();
		expect(group.expired.peek()).toBeUndefined();

		clock.set(11_000);
		expect(await raced).toMatchObject({ code: StreamCode.Old });
		expect(group.expired.peek()).toMatchObject({ code: StreamCode.Old });
	} finally {
		producer.finish();
		producer.close();
	}
});

test("a drained group finishes cleanly after the live edge advances", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(5000) });
	const track = producer.subscribe();
	appendFrozen(producer, "old");

	const group = await track.recvGroup();
	if (!group) throw new Error("missing group");
	expect(await group.readFrame().then(frameText)).toBe("old");

	appendFrozen(producer, "new");

	expect(await group.readFrame()).toBeUndefined();
	expect(group.done).toBe(true);
});

// A stalled track serves its newest group and skips the ones before it by the wall clock:
// maxAge measures how long ago each group's successor arrived as well as media time, so a
// publisher that stops writing cannot keep its superseded groups deliverable. The cache still
// holds them, since two seconds is well inside its idle window: this is staleness, not eviction.
test("a stalled track serves only its newest group", () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(1000) });
	try {
		for (const millis of [0, 10, 20]) appendAt(producer, millis);
		expect(drain(producer.subscribe(withMax({ delay: { max: Duration.millis(1000) } })))).toEqual([2n, 1n, 0n]);

		// Nothing is written again: media time stands still.
		clock.set(12_000);
		expect(drain(producer.subscribe(withMax({ delay: { max: Duration.millis(1000) } })))).toEqual([2n]);
	} finally {
		producer.finish();
		producer.close();
	}
});

// A peer whose timestamps barely advance never ages a group out on media time. The wall
// clock still does.
test("frozen timestamps still age out by wall clock", () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const frame = () => appendFrozen(producer);
	try {
		frame();
		clock.set(10_500);
		frame();
		clock.set(11_300);
		frame();

		// Group 0's successor arrived 800ms ago, group 1's just now.
		expect(drain(producer.subscribe(withMax({ delay: { max: Duration.millis(1000) } })))).toEqual([2n, 1n, 0n]);
		clock.set(11_500);
		expect(drain(producer.subscribe(withMax({ delay: { max: Duration.millis(1000) } })))).toEqual([2n, 1n]);
		clock.set(12_500);
		expect(drain(producer.subscribe(withMax({ delay: { max: Duration.millis(1000) } })))).toEqual([2n]);
	} finally {
		producer.finish();
		producer.close();
	}
});

// Groups that arrive at once are judged by media time, which convicts them before the wall
// clock can.
test("a startup burst ages out by media time", () => {
	manualTime(10_000);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	try {
		for (let second = 0; second < 5; second++) appendAt(producer, second * 1000);
		// Group N reaches N + 1 seconds against the 4s edge: groups 0 and 1 are 3s and 2s
		// behind, past 1.5s. Their successors arrived just now.
		expect(drain(producer.subscribe(withMax({ delay: { max: Duration.millis(1500) } })))).toEqual([4n, 3n, 2n]);
	} finally {
		producer.finish();
		producer.close();
	}
});

test("the latest whole group never ages", () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.ZERO });
	const group = hooks.appendNext(producer);
	group.writeFrame(textFrame("x", Timestamp.fromMillis(0)));
	group.finishAt(40n);
	clock.set(11_000);
	expect(drain(producer.subscribe())).toEqual([0n]);
	hooks.createEmpty(producer, 50n);
	expect(drain(producer.subscribe())).toEqual([50n]);
});

test("media expiry reaches past an empty group", () => {
	manualTime(10_000);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	hooks.appendNext(producer);
	hooks.appendNext(producer).finish();
	appendAt(producer, 1000);
	appendAt(producer, 2000);
	expect(drain(producer.subscribe(withMax({ delay: { max: Duration.millis(1000) } })))).toEqual([3n, 2n]);
});

test("a tail bounds earlier groups without placing frame zero", () => {
	manualTime(10_000);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	hooks.appendNext(producer);
	const tail = hooks.receiveGroup(producer, { start: 1n, offset: 1 });
	tail.writeFrame(textFrame("first known", Timestamp.fromMillis(1000)));
	tail.writeFrame(textFrame("edge", Timestamp.fromMillis(2000)));
	const read = (ms: number) => drain(producer.subscribe(withMax({ delay: { max: Duration.millis(ms) } })));
	expect(read(1001)).toContain(0n);
	expect(read(1000)).not.toContain(0n);
});

// A read parked on a superseded group is released by the wall clock alone: nothing is
// written after its successor arrives, so no write could wake it.
test("a parked read wakes at its wall deadline", async () => {
	for (const timescale of [undefined, Timescale.MILLI]) {
		const clock = manualTime(10_000);
		const producer = new TrackProducer("test", { timescale, maxAge: null });
		try {
			const track = producer.subscribe(withMax({ delay: { max: Duration.millis(1000) } }));
			const held = hooks.appendNext(producer);
			held.writeFrame({
				payload: enc.encode("x"),
				timestamp: timescale ? Timestamp.fromMillis(0) : Timestamp.unscaled(held.start),
			});
			const group = track.tryRecvGroup();
			if (!group) throw new Error("missing group");
			expect(await group.readFrame().then(frameText)).toBe("x");

			// The successor never presents a frame, so media time never bounds the held group.
			hooks.appendNext(producer);
			let woken = false;
			const read = group.readFrame().then(
				() => undefined,
				(err: unknown) => {
					woken = true;
					return err;
				},
			);
			await Promise.resolve();

			await clock.advanceTo(10_900);
			expect(woken).toBe(false);
			await clock.advanceTo(11_000);
			expect(await read).toMatchObject({ code: StreamCode.Old });
		} finally {
			producer.finish();
			producer.close();
			clock.installed.close();
		}
	}
});

// Write groups at `keys`, each presenting at its key in milliseconds, then idle the cache past its
// window but for the ones not in `evicted`, read meanwhile: the next write lets those go.
async function idleBut(keys: bigint[], evicted: bigint[]) {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	for (const key of keys) putGroup(producer, key, Number(key));
	await clock.advanceTo(10_000 + CACHE_WINDOW_MS / 2);
	const reader = producer.subscribe(withMax({ delay: { max: null } }));
	for (const key of keys) {
		if (evicted.includes(key)) continue;
		const group = hooks.cachedGroup(reader, key);
		if (!group) throw new Error(`group ${key} is cached`);
		hooks.refreshGroup(group);
		group.close();
	}
	reader.close();
	clock.set(10_000 + CACHE_WINDOW_MS + 200);
	return { producer, clock };
}

// Assert the cache keeps the groups at `keys` but those in `evicted`, so a test of what outlives an
// eviction first proves the eviction happened.
function expectEvicted(producer: TrackProducer, keys: bigint[], evicted: bigint[]) {
	for (const key of keys) {
		expect([key, hooks.producerHoldsGroup(producer, key)]).toEqual([key, !evicted.includes(key)]);
	}
}

// Whether the cache keeps group `key` in any state, an aborted one included, which `cachedGroup`
// never offers.
function keeps(producer: TrackProducer, key: bigint): boolean {
	const probe = producer.subscribe();
	const landed = hooks.landed(probe, key, key + 1n);
	probe.close();
	return landed !== undefined;
}

// A group stays stale once the cache lets its successor go: the one gone still bounds its reach
// and starts its wall clock, rather than the next group the cache happens to keep. Mirrors the
// Rust `an_evicted_successor_still_bounds_the_reach`.
test("an evicted successor still bounds the reach", async () => {
	for (const [evicted, read] of [
		[[], [6000n, 5000n, 1000n]],
		[[1000n], [6000n, 5000n]],
	]) {
		const { producer, clock } = await idleBut([0n, 1000n], evicted);
		try {
			for (const key of [5000n, 6000n]) putGroup(producer, key, Number(key));
			expectEvicted(producer, [0n, 1000n], evicted);
			const subscriber = producer.subscribe(withMax({ delay: { max: Duration.millis(2000) } }));
			expect(drainGroups(subscriber)).toEqual(read);
		} finally {
			producer.finish();
			producer.close();
			clock.installed.close();
		}
	}
});

// An evicted empty group does not hide the stamped group the cache let go of above it, whichever
// landed first: the index keeps the lowest stamped group, whether or not the reader's ranges cover
// it. The budget outlasts the idle wait, so only media time can convict. Mirrors the
// Rust `an_evicted_empty_group_keeps_the_start_evicted_above_it`.
test("an evicted empty group keeps the start evicted above it", async () => {
	const skipping = [{ end: 500n }, { start: 120_000n }];
	const cases: [bigint[], typeof skipping | undefined, bigint[]][] = [
		[[500n, 1000n], undefined, [120_000n]],
		[[1000n, 500n], undefined, [120_000n]],
		[[500n, 1000n], skipping, [120_000n]],
		[[1000n, 500n], skipping, [120_000n]],
	];
	for (const [order, ranges, read] of cases) {
		const clock = manualTime(10_000);
		const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
		try {
			putGroup(producer, 0n, 0);
			for (const key of order) putGroup(producer, key, key === 500n ? undefined : Number(key));
			await clock.advanceTo(10_000 + CACHE_WINDOW_MS / 2);
			const reader = producer.subscribe(withMax({ delay: { max: null } }));
			const held = hooks.cachedGroup(reader, 0n);
			if (!held) throw new Error("group 0 is cached");
			hooks.refreshGroup(held);
			held.close();
			reader.close();
			clock.set(10_000 + CACHE_WINDOW_MS + 200);
			putGroup(producer, 120_000n, 120_000);
			expectEvicted(producer, [0n, 500n, 1000n], [500n, 1000n]);
			const subscriber = producer.subscribe(withMax({ ranges, delay: { max: Duration.millis(60_000) } }));
			expect({ order, ranges, read: drainGroups(subscriber) }).toEqual({ order, ranges, read });
		} finally {
			producer.finish();
			producer.close();
			clock.installed.close();
		}
	}
});

// Mirrors the Rust a_departed_stamp_splits_the_wanted_keys.
test("a departed stamp passes only the owed keys below it", async () => {
	const clock = manualTime(10_000);
	const producer = receivedTrack({ timescale: Timescale.MILLI });
	// A proven feed's holes stay owed however long the cache takes to let 500 and 900 go.
	hooks.proveTrack(producer);
	try {
		putGroup(producer, 0n, 0);
		putGroup(producer, 500n);
		putGroup(producer, 900n, 900);
		await clock.advanceTo(10_000 + CACHE_WINDOW_MS / 2);
		// Group 0 stays, so the holes above it stay owed.
		const reader = producer.subscribe(withMax({ delay: { max: null } }));
		const held = hooks.cachedGroup(reader, 0n);
		if (!held) throw new Error("group 0 is cached");
		hooks.refreshGroup(held);
		held.close();
		reader.close();
		clock.set(10_000 + CACHE_WINDOW_MS + 200);
		const edge = hooks.createEmpty(producer, 2000n);
		edge.writeFrame(textFrame("x", Timestamp.fromMillis(2000)));
		edge.writeFrame(textFrame("edge", Timestamp.fromMillis(3000)));
		expectEvicted(producer, [0n, 500n, 900n, 2000n], [500n, 900n]);
		const live = { live: { min: null, max: Duration.millis(1500) } };
		const subscriber = producer.subscribe({
			ranges: [{ start: live, end: 399n }, { start: live }],
			placed: new Map([
				[0, 0n],
				[1, 800n],
			]),
		});
		// 900's stamp puts the keys below 900 past the budget, but 2000 bounds those from 900 at
		// 1 s behind the edge, inside it.
		expect(hooks.owes(subscriber, 1n, 900n)).toBe(false);
		expect(hooks.owes(subscriber, 1n, 2000n)).toBe(true);
		subscriber.close();
		edge.finish();
	} finally {
		producer.finish();
		producer.close();
		clock.installed.close();
	}
});

// A reader whose runs skip a cached group is bounded by its own successor once the cache lets it
// go, past a group gone it does not serve. Mirrors the Rust
// `an_evicted_successor_past_an_unserved_one_still_bounds_the_reach`.
test("an evicted successor past an unserved one still bounds the reach", async () => {
	for (const evicted of [[], [1000n, 3000n]]) {
		const { producer, clock } = await idleBut([0n, 1000n, 2000n, 3000n], evicted);
		try {
			putGroup(producer, 4000n, 4000);
			expectEvicted(producer, [0n, 1000n, 2000n, 3000n], evicted);
			const subscriber = producer.subscribe(
				withMax({ ranges: [{ end: 0n }, { start: 3000n }], delay: { max: Duration.millis(500) } }),
			);
			expect({ evicted, stale: drainGroups(subscriber).includes(0n) }).toEqual({ evicted, stale: false });
		} finally {
			producer.finish();
			producer.close();
			clock.installed.close();
		}
	}
});

// A live join measures the edge by the newest group, so letting an older group go whose later
// frames run past it moves the start nowhere. Mirrors the Rust
// `a_join_ignores_an_evicted_older_group_running_past_the_edge`.
test("a join ignores an evicted older group running past the edge", async () => {
	// Groups far enough apart that a max wider than the cache's window still tells them apart.
	const step = CACHE_WINDOW_MS * 4;
	const [first, second, third] = [1, 2, 3].map((n) => BigInt(n * step));
	for (const evicted of [false, true]) {
		const clock = manualTime(10_000);
		const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
		try {
			// A copy received from past its first frame, never checked against its neighbors, so its
			// frames may run past where the groups above start.
			const old = hooks.receiveGroup(producer, { start: first, offset: 1 });
			old.writeFrame(textFrame("x", Timestamp.fromMillis(step)));
			putGroup(producer, second, step * 2);
			putGroup(producer, third, step * 3);
			old.writeFrame(textFrame("x", Timestamp.fromMillis(step * 10)));
			old.finish();
			await clock.advanceTo(10_000 + CACHE_WINDOW_MS / 2);
			const reader = producer.subscribe(withMax({ delay: { max: null } }));
			for (const key of evicted ? [second, third] : [first, second, third]) {
				// The copy of the first is read from where it holds.
				const group = hooks.cachedGroup(reader, key, key === first ? 1 : 0);
				if (!group) throw new Error(`group ${key} is cached`);
				hooks.refreshGroup(group);
				group.close();
			}
			reader.close();
			clock.set(10_000 + CACHE_WINDOW_MS + 200);
			putGroup(producer, third + 1n, step * 3 + 1);
			expectEvicted(producer, [first, second, third], evicted ? [first] : []);
			const subscriber = producer.subscribe(within(CACHE_WINDOW_MS * 2));
			expect({ evicted, read: drainGroups(subscriber) }).toEqual({ evicted, read: [third + 1n, third, second] });
		} finally {
			producer.finish();
			producer.close();
			clock.installed.close();
		}
	}
});

// A local track places a time start at the group containing it even once the cache let that
// group go: an older group the cache happens to keep never stands in for it. Mirrors the Rust
// `a_local_time_start_ignores_an_older_group_kept_past_an_evicted_one`.
test("a local time start ignores an older group kept past an evicted one", async () => {
	for (const [evicted, read] of [
		[[], [3000n, 2000n]],
		[[2000n], [3000n]],
		[[1000n, 2000n], [3000n]],
	]) {
		const { producer, clock } = await idleBut([1000n, 2000n], evicted);
		try {
			putGroup(producer, 3000n, 3000);
			expectEvicted(producer, [1000n, 2000n], evicted);
			const subscriber = producer.subscribe({ ranges: [{ start: 2500n }] });
			expect(drainGroups(subscriber)).toEqual(read);
		} finally {
			producer.finish();
			producer.close();
			clock.installed.close();
		}
	}
});

// Evicting a recorded successor nobody read leaves its mirror a reader-side gap, which is not
// a failure: the held group is still judged by that successor's arrival, not the next one's.
test("an evicted successor with unread frames still starts the wall clock", async () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	try {
		const budget = 2 * CACHE_WINDOW_MS;
		const track = producer.subscribe(withMax({ delay: { max: Duration.millis(budget) } }));
		// Frozen media time, so only the wall clock convicts.
		const write = () => appendFrozen(producer);
		write();
		const group = track.tryRecvGroup();
		if (!group) throw new Error("missing group");
		expect(await group.readFrame().then(frameText)).toBe("x");

		let stale = false;
		const guarded = race([new Promise<never>(() => {}), group.expired]).then((err) => {
			stale = true;
			return err;
		});
		const successor = write(); // left unread
		await settle();
		// A later live edge past the cache window, so the successor ages out of the cache.
		await clock.advanceTo(10_000 + CACHE_WINDOW_MS + 10_000);
		write();
		expect(hooks.producerHoldsGroup(producer, successor)).toBe(false);

		await clock.advanceTo(10_000 + budget - 1);
		expect(stale).toBe(false);
		await clock.advanceTo(10_000 + budget);
		expect(stale).toBe(true);
		expect(await guarded).toMatchObject({ code: StreamCode.Old });
	} finally {
		producer.finish();
		producer.close();
	}
});

// A held group's recorded successor that failed hands the wall clock on to the next live
// group, even when the write that brings that group in also evicts the failed one before the
// guard looks again, rather than convicting by the failed one's arrival.
test("a failed successor hands the wall clock on after the cache evicts it", async () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	try {
		const budget = 2 * CACHE_WINDOW_MS;
		const track = producer.subscribe(withMax({ delay: { max: Duration.millis(budget) } }));
		const held = hooks.appendNext(producer);
		held.writeFrame({ payload: enc.encode("x"), timestamp: Timestamp.fromMillis(0) });
		held.finish();
		const group = track.tryRecvGroup();
		if (!group) throw new Error("missing group");
		expect(await group.readFrame().then(frameText)).toBe("x");

		let stale = false;
		const guarded = race([new Promise<never>(() => {}), group.expired]).then((err) => {
			stale = true;
			return err;
		});
		const failed = hooks.appendNext(producer);
		await settle();

		// Past the cache window, so the next write evicts the failed successor at once.
		const replacement = 10_000 + CACHE_WINDOW_MS + 10_000;
		await clock.advanceTo(replacement);
		hooks.abortGroup(failed, new Error("upstream failed"));
		const live = hooks.appendNext(producer);
		// Frozen media time, presenting at its key, so only the wall clock convicts.
		live.writeFrame({ payload: enc.encode("y"), timestamp: Timestamp.fromMillis(Number(live.start)) });
		live.finish();
		// An aborted group is no cache hit, so ask for what the cache keeps of it.
		expect(hooks.landed(track, failed.start, failed.start + 1n)).toBeUndefined();

		await clock.advanceTo(10_000 + budget + 1);
		expect(stale).toBe(false);
		await clock.advanceTo(replacement + budget - 1);
		expect(stale).toBe(false);
		await clock.advanceTo(replacement + budget);
		expect(stale).toBe(true);
		expect(await guarded).toMatchObject({ code: StreamCode.Old });
	} finally {
		producer.finish();
		producer.close();
	}
});

// Empty groups are handed out like any other and retired by the wall clock like an untimed
// one, whether they finished without a frame or are still open with none. A publisher
// flooding a run of them cannot pin the group before the run either.
test("a run of empty groups ages out by wall clock", () => {
	const RUN = 1000;
	const clock = manualTime(10_000);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	try {
		const track = hooks.serves(producer.subscribe(withMax({ delay: { max: Duration.millis(1000) } })));
		producer.writeFrame({ payload: enc.encode("x"), timestamp: Timestamp.fromMillis(0) });
		for (let key = 1; key <= RUN; key++) {
			const group = hooks.appendNext(producer);
			if (key % 2 === 0) group.finish();
		}
		appendAt(producer, 10);
		expect(drain(producer.subscribe(withMax({ delay: { max: Duration.millis(1000) } })))).toHaveLength(RUN + 2);

		clock.set(11_000);
		expect(drain(track)).toEqual([BigInt(RUN + 1)]);
		expect(drain(producer.subscribe(withMax({ delay: { max: Duration.millis(1000) } })))).toEqual([
			BigInt(RUN + 1),
		]);
	} finally {
		producer.finish();
		producer.close();
	}
});

test("a live track retains its newest closed group through idle expiry", async () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(100) });
	try {
		// A late older group must not replace the protected newest snapshot.
		for (const key of [2n, 1n]) {
			const group = hooks.createEmpty(producer, key);
			group.writeFrame({ payload: enc.encode("snapshot"), timestamp: Timestamp.fromMillis(Number(key)) });
			group.finish();
		}
		await clock.advanceTo(10_000 + CACHE_WINDOW_MS + 200);
		const replay = producer.subscribe(withMax({ delay: { max: Duration.millis(100) } }));
		expectEvicted(producer, [1n, 2n], [1n]);
		expect(replay.tryRecvGroup()?.start).toBe(2n);
		expect(replay.tryRecvGroup()).toBeUndefined();
		replay.close();
	} finally {
		producer.finish();
		producer.close();
	}
});

// Retention is the wall-clock half of the split: it reclaims idle content on its own
// schedule, and a reader that loses unread frames to it sees a gap. The subscription
// budget is timestamp-only and says nothing here (the empty successor has no timestamp
// to bound the held group with).
test("retention eviction surfaces as a gap for a handed-out group", async () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(100) });
	const track = producer.subscribe(withMax({ delay: { max: Duration.millis(100) } }));
	const source = hooks.appendNext(producer);
	source.writeFrame(textFrame("first", Timestamp.fromMillis(Number(source.start))));
	source.writeFrame(textFrame("tail", Timestamp.fromMillis(Number(source.start))));
	source.finish();

	const group = await track.recvGroup();
	if (!group) throw new Error("missing group");
	expect(new TextDecoder().decode((await group.readFrame())?.payload)).toBe("first");

	clock.set(10_000 + CACHE_WINDOW_MS + 200);
	hooks.appendNext(producer);

	await expect(group.readFrame()).rejects.toMatchObject({ code: StreamCode.Evicted });
});

test("idle expiry reclaims an ended track's held mirror", async () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(100) });
	const track = producer.subscribe(withMax({ delay: { max: Duration.millis(100) } }));
	const source = hooks.appendNext(producer);
	source.writeFrame(textFrame("first", Timestamp.fromMillis(Number(source.start))));
	source.writeFrame(textFrame("tail", Timestamp.fromMillis(Number(source.start))));
	source.finish();

	const group = await track.recvGroup();
	if (!group) throw new Error("missing group");
	expect(new TextDecoder().decode((await group.readFrame())?.payload)).toBe("first");

	producer.finish();
	producer.close();
	clock.set(10_000 + CACHE_WINDOW_MS + 200);
	producer.subscribe(withMax({ delay: { max: Duration.millis(100) } }));

	await expect(group.readFrame()).rejects.toMatchObject({ code: StreamCode.Evicted });
});

test("an idle live edge ages out once a newer group arrives", async () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(100) });
	const track = producer.subscribe(withMax({ delay: { max: Duration.millis(100) } }));
	const edge = hooks.appendNext(producer);
	edge.writeFrame(textFrame("first", Timestamp.fromMillis(Number(edge.start))));

	const group = await track.recvGroup();
	if (!group) throw new Error("missing group");
	expect(await group.readFrame().then(frameText)).toBe("first");

	// A prune while it is still the live edge keeps it, and finds nothing else to age out.
	clock.set(10_000 + CACHE_WINDOW_MS + 200);
	producer.subscribe(withMax({ delay: { max: Duration.millis(100) } }));

	// A successor ends the exemption, and the group is long past the window, so the
	// write evicts it rather than a later wakeup.
	clock.set(10_000 + CACHE_WINDOW_MS + 4_000);
	hooks.appendNext(producer);
	const read = group.readFrame().then(
		() => "clean end",
		(err: unknown) => err,
	);
	expect(await Promise.race([read, settle().then(() => "still parked")])).toMatchObject({ code: StreamCode.Evicted });
});

test("an abandoned open group ages out with no further write", async () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	try {
		// A budget past the cache window, so the eviction rather than the budget ends it.
		const track = producer.subscribe(
			withMax({ order: "ascending", delay: { max: Duration.millis(2 * CACHE_WINDOW_MS) } }),
		);
		const stalled = hooks.appendNext(producer);
		stalled.writeFrame(textFrame("first", Timestamp.fromMillis(Number(stalled.start))));
		hooks.appendNext(producer);

		const group = await track.recvGroup();
		if (!group) throw new Error("missing group");
		expect(await group.readFrame().then(frameText)).toBe("first");
		const read = group.readFrame().catch((err: unknown) => err);
		await clock.advanceTo(10_000 + CACHE_WINDOW_MS + SWEEP_LAG_MS);
		expect(await read).toMatchObject({ code: StreamCode.Evicted });
	} finally {
		producer.finish();
		producer.close();
	}
});

test("publisher maxAge does not change the idle cache deadline", async () => {
	for (const maxAge of [Duration.millis(30), Duration.millis(2 ** 31 + 10_000)]) {
		const clock = manualTime(10_000);
		const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge });
		try {
			const idle = hooks.appendNext(producer);
			idle.writeFrame(textFrame("cached", Timestamp.fromMillis(Number(idle.start))));
			hooks.appendNext(producer);
			// Eviction ends the idle open group a cache window after its last write, give or take
			// the lag of the pool's sweep.
			await clock.advanceTo(10_000 + CACHE_WINDOW_MS - 1);
			expect(idle.closed.peek()).toBeUndefined();
			await clock.advanceTo(10_000 + CACHE_WINDOW_MS + SWEEP_LAG_MS);
			expect(idle.closed.peek()).toMatchObject({ code: StreamCode.Evicted });
		} finally {
			producer.finish();
			producer.close();
			clock.installed.close();
		}
	}
});

test("retention pruning preserves clean EOF for a drained mirror", async () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(100) });
	const track = producer.subscribe(withMax({ delay: { max: Duration.millis(100) } }));
	const source = hooks.appendNext(producer);
	source.writeFrame(textFrame("only", Timestamp.fromMillis(Number(source.start))));
	source.finish();

	const group = await track.recvGroup();
	if (!group) throw new Error("missing group");
	expect(await group.readFrame().then(frameText)).toBe("only");
	expect(await group.readFrame()).toBeUndefined();

	producer.finish();
	producer.close();
	clock.set(10_000 + CACHE_WINDOW_MS + 200);
	producer.subscribe(withMax({ delay: { max: Duration.millis(100) } }));
	expectEvicted(producer, [source.start], [source.start]);

	expect(await group.readFrame()).toBeUndefined();
	expect(await group.closed).toBeNull();
});

test("system clock changes do not affect the latency budget", async () => {
	const clock = manualTime(10_000);
	clock.stepWall(10_000);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(100) });
	const track = producer.subscribe(withMax({ order: "ascending", delay: { max: Duration.millis(100) } }));
	appendFrozen(producer, "old");

	clock.stepWall(20_000);
	appendFrozen(producer, "new");

	expect((await track.recvGroup())?.start).toBe(0n);
	expect((await track.recvGroup())?.start).toBe(1n);
});

test("frame readiness cancels the losing latency waiter", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(5000) });
	const track = producer.subscribe(withMax({ delay: { max: Duration.millis(5000) } }));
	const source = hooks.appendNext(producer);
	const group = await track.recvGroup();
	if (!group) throw new Error("missing group");

	for (let i = 0; i < 110; i++) {
		const pending = group.readFrame();
		source.writeFrame(textFrame(`${i}`, Timestamp.fromMillis(Number(source.start))));
		expect(new TextDecoder().decode((await pending)?.payload)).toBe(`${i}`);
	}
});

test("latency budget retains a consumed live-edge anchor", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(5000) });
	const track = producer.subscribe();

	const edge = hooks.createEmpty(producer, 2n);
	edge.writeFrame({ payload: enc.encode("edge"), timestamp: Timestamp.fromMillis(2000) });
	edge.finish();
	expect((await track.recvGroup())?.start).toBe(2n);

	const late = hooks.createEmpty(producer, 1n);
	late.writeFrame({ payload: enc.encode("late"), timestamp: Timestamp.fromMillis(0) });
	late.finish();
	producer.finish();
	producer.close();

	expect(track.recvGroup()).resolves.toBeUndefined();
});

test("an aborted live-edge anchor does not make older content stale", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(5000) });

	const edge = hooks.createEmpty(producer, 2n);
	edge.writeFrame({ payload: enc.encode("edge"), timestamp: Timestamp.fromMillis(2000) });
	hooks.abortGroup(edge, new Error("aborted"));

	const older = hooks.createEmpty(producer, 1n);
	older.writeFrame({ payload: enc.encode("older"), timestamp: Timestamp.fromMillis(0) });
	older.finish();

	// A join reaching back past every group under a zero max: the aborted group is no live edge, so
	// the older one is the newest it judges by.
	const track = producer.subscribe(everyRange(superseding(), { order: "ascending" }));
	expect((await track.recvGroup())?.start).toBe(1n);
	track.close();
});

test.each([
	["arrival", "descending"],
	["arrival", "ascending"],
	["ordered", "descending"],
] as const)("subscription bounds stay reader-local for %s reads, %s", async (mode, order) => {
	const producer = hooks.pendingTrack("test");
	const everything = producer.subscribe({ ranges: [{}] });
	const subscription = (range: { start?: bigint; end?: bigint }) => ({ ranges: [{ ...range, order }] });
	const subscriber = producer.subscribe(subscription({ start: 1n, end: 2n }));
	const ordered = mode === "ordered" ? subscriber.ordered() : undefined;
	const read = () => (ordered ? ordered.nextGroup() : subscriber.recvGroup());
	try {
		for (let key = 0n; key < 5n; key++) hooks.createEmpty(producer, key);
		expect((await everything.recvGroup())?.start).toBe(4n);
		const got: (bigint | undefined)[] = [];
		// Replacing the ranges reads on from the same reader. Arrival readers can then offer the
		// unread group below the old floors, in Group Order with what they hold; ordered ones cannot
		// rewind. Mirrors the Rust `a_widened_history_read_offers_a_group_it_passed_over`.
		for (const [range, count] of [
			[undefined, 2],
			[{ start: 3n, end: 3n }, 1],
			[{ end: 4n }, ordered ? 1 : 2],
		] as const) {
			if (range) subscriber.update(subscription(range));
			for (let left = count; left > 0; left--) got.push((await read())?.start);
			// A bounded read ends once its window is read, as in Rust, though the track goes on.
			expect(await read()).toBeUndefined();
		}
		const want = {
			ordered: [1n, 2n, 3n, 4n],
			descending: [2n, 1n, 3n, 4n, 0n],
			ascending: [1n, 2n, 3n, 0n, 4n],
		};
		expect(got).toEqual(want[ordered ? "ordered" : order]);
		// An open range parks at the live edge instead.
		subscriber.update(subscription({ start: 5n }));
		const pending = read();
		expect(await Promise.race([pending, Promise.resolve("pending")])).toBe("pending");
		producer.finish();
		producer.close();
		expect(await pending).toBeUndefined();
	} finally {
		subscriber.close();
		everything.close();
		producer.finish();
		producer.close();
	}
});

test("subscription updates narrow the cursor before its first read", async () => {
	const producer = hooks.pendingTrack("test");
	const everything = producer.subscribe(withMax({ delay: { max: Duration.millis(5000) } }));
	const track = producer.subscribe(withMax({ delay: { max: Duration.millis(5000) } }));
	try {
		for (let key = 0n; key < 5n; key++) hooks.createEmpty(producer, key);
		track.update(
			withMax({
				delay: { max: Duration.millis(5000) },
				ranges: [{ start: 3n, end: 3n }],
			}),
		);
		expect((await track.recvGroup())?.start).toBe(3n);
		// Its window read, the bounded read ends.
		expect(await track.recvGroup()).toBeUndefined();
	} finally {
		track.close();
		everything.close();
		producer.finish();
		producer.close();
	}
});

test("a subscription cap chooses its own live edge", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(5000) });
	const everything = producer.subscribe(withMax({ delay: { max: Duration.millis(5000) } }));
	const track = producer.subscribe(withMax({ delay: { max: Duration.ZERO }, ranges: [{ end: 1n }] }));
	try {
		for (let key = 0; key < 5; key++) appendAt(producer, key * 1000, `${key}`);
		expect((await track.recvGroup())?.start).toBe(1n);
		track.update(withMax({ delay: { max: Duration.ZERO }, ranges: [{ start: 3n, end: 3n }] }));
		expect((await track.recvGroup())?.start).toBe(3n);
	} finally {
		track.close();
		everything.close();
		producer.finish();
		producer.close();
	}
});

test("withRange with an excluded end of 0 is the empty range and does not ride another subscriber's demand", async () => {
	const producer = hooks.pendingTrack("test");
	const everything = producer.subscribe({ ranges: [{}] });
	const empty = producer.subscribe({ ranges: [{}] }).withRange({ end: { excluded: 0n } });

	for (let key = 0n; key < 3n; key++) hooks.createEmpty(producer, key);

	expect((await everything.recvGroup())?.start).toBe(2n);
	const pending = empty.recvGroup();
	expect(await Promise.race([pending, Promise.resolve("pending")])).toBe("pending");

	empty.withRange({ end: { excluded: 2n } });
	expect((await pending)?.start).toBe(1n);
	expect((await empty.recvGroup())?.start).toBe(0n);

	empty.withRange({});
	expect((await empty.recvGroup())?.start).toBe(2n);
});

// Completion depends on unread groups inside the range, even when the cache holds more.
for (const ordered of [false, true]) {
	for (const end of [0n, 3n, 4n]) {
		test(`a clean close finishes a capped ${ordered ? "ordered" : "arrival"} reader at ${end}`, () => {
			const producer = hooks.pendingTrack("test");
			const subscriber = producer
				.subscribe(withMax({ delay: { max: null } }))
				.withRange({ end: { excluded: end } });
			if (ordered) subscriber.ordered();
			const read = () => (ordered ? hooks.tryNextGroup(subscriber) : hooks.tryRecvGroup(subscriber, false));
			// Key order, or the default Group Order, newest first.
			const inOrder = (keys: bigint[]) => (ordered ? keys : keys.toReversed());
			for (const key of [0n, 2n, 4n]) hooks.createEmpty(producer, key).finish();
			producer.finish();
			producer.close();

			for (const key of inOrder([0n, 2n].filter((key) => key < end))) {
				expect(read()).toMatchObject({ kind: "group", group: { start: key } });
			}
			expect(read()).toEqual({ kind: "done" });

			// Ending a read preserves the cache for a later widened range.
			subscriber.withRange({});
			for (const key of inOrder([0n, 2n, 4n].filter((key) => key >= end))) {
				expect(read()).toMatchObject({ kind: "group", group: { start: key } });
			}
			expect(read()).toEqual({ kind: "done" });
			subscriber.close();
		});
	}
}

test("withRange caps the live edge used by the latency budget", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(5000) });
	const track = producer.subscribe();
	track.withRange({ end: { excluded: 2n } });

	for (const timestamp of [0, 1000, 2000]) appendAt(producer, timestamp, `${timestamp}`);

	expect((await track.recvGroup())?.start).toBe(1n);
	track.withRange({});
	expect((await track.recvGroup())?.start).toBe(2n);
});

// The frame helpers ride the group cursor, so its bounds apply to them too: a group
// above the cap stays cached across a clean close until the cap admits it.
test("withRange caps frame-level reads like the group cursor", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(5000) });
	const track = producer.subscribe(withMax({ delay: { max: Duration.millis(5000) } })).ordered();
	track.withRange({ end: { excluded: 1n } });

	producer.writeFrame({ payload: enc.encode("zero"), timestamp: Timestamp.fromMillis(0) });
	producer.writeFrame({ payload: enc.encode("one"), timestamp: Timestamp.fromMillis(1) });
	producer.finish();
	producer.close();

	expect((await track.readFrame())?.group).toBe(0n);

	// The current range is finished; widening it still offers the cached frames.
	expect(await track.readFrame()).toBeUndefined();
	track.withRange({ end: { excluded: 2n } });
	expect((await track.readFrame())?.group).toBe(1n);
	expect(await track.readFrame()).toBeUndefined();
});

test("local cursor bounds can skip, pause, and release buffered groups", async () => {
	const producer = hooks.pendingTrack("test");
	const track = producer.subscribe({ ranges: [{}] }).ordered();

	for (let key = 0n; key < 5n; key++) hooks.createEmpty(producer, key);

	track.withRange({ start: { included: 1n }, end: { excluded: 3n } });
	expect((await track.nextGroup())?.start).toBe(1n);
	expect((await track.nextGroup())?.start).toBe(2n);

	const pending = track.nextGroup();
	expect(await Promise.race([pending, Promise.resolve("pending")])).toBe("pending");

	track.withRange({ start: { included: 4n }, end: { excluded: 5n } });
	expect((await pending)?.start).toBe(4n);
});

// A relay can ingest back-to-back groups micro-reordered (the upstream leg sends
// newest-first). The older group is cached and in demand, so serving must still
// deliver it; a sequence cursor would skip it permanently.
test("recvGroup serves a late arrival after a newer group", async () => {
	const producer = hooks.pendingTrack("test");
	const track = producer.subscribe({ ranges: [{}] });

	hooks.createEmpty(producer, 2n);
	expect((await track.recvGroup())?.start).toBe(2n);

	// Group 1 lands after group 2 was already served.
	hooks.createEmpty(producer, 1n);
	expect((await track.recvGroup())?.start).toBe(1n);

	// Staleness is the latency window's job, not arrival order's: the track
	// still finishes normally afterward.
	producer.finish();
	producer.close();
	expect(await track.recvGroup()).toBeUndefined();
});

// Both cursors retain beyond-cap groups for widening, even after a clean close.
test("withRange parks recvGroup beyond the cap and a raised cap re-offers", async () => {
	const producer = hooks.pendingTrack("test");
	const track = producer.subscribe({ ranges: [{}] });

	for (let key = 0n; key < 3n; key++) hooks.createEmpty(producer, key).finish();

	track.withRange({ end: { excluded: 2n } });
	expect((await track.recvGroup())?.start).toBe(1n);
	expect((await track.recvGroup())?.start).toBe(0n);

	const pending = track.recvGroup();
	expect(await Promise.race([pending, Promise.resolve("pending")])).toBe("pending");

	// A clean close ends the pending read without discarding the cached group.
	producer.finish();
	producer.close();
	expect(await pending).toBeUndefined();

	track.withRange({});
	expect((await track.recvGroup())?.start).toBe(2n);
	expect(await track.recvGroup()).toBeUndefined();
});

// A group beyond the cap must not block in-range groups that arrive behind it:
// a relay can ingest a burst micro-reordered (newest first).
test("recvGroup serves in-range groups that arrive behind a capped one", async () => {
	const producer = hooks.pendingTrack("test");
	const track = producer.subscribe({ ranges: [{}] });

	track.withRange({ end: { excluded: 2n } });

	// Reordered burst: the beyond-cap group arrives first.
	hooks.createEmpty(producer, 2n);
	hooks.createEmpty(producer, 0n);
	hooks.createEmpty(producer, 1n);

	expect((await track.recvGroup())?.start).toBe(1n);
	expect((await track.recvGroup())?.start).toBe(0n);

	const pending = track.recvGroup();
	expect(await Promise.race([pending, Promise.resolve("pending")])).toBe("pending");

	track.withRange({ end: { excluded: 3n } });
	expect((await pending)?.start).toBe(2n);
});

// A raised floor drops parked groups it overtook instead of re-offering them once the cap
// rises.
test("withRange drops groups recvGroup parked at the cap", async () => {
	const producer = new TrackProducer("test", {});
	const track = producer.subscribe();

	track.withRange({ end: { excluded: 1n } });
	hooks.createEmpty(producer, 1n);
	const pending = track.recvGroup();
	expect(await Promise.race([pending, Promise.resolve("pending")])).toBe("pending");

	track.withRange({ start: { included: 2n } });
	hooks.createEmpty(producer, 2n);

	// The overtaken parked group is dropped, not re-offered.
	expect((await pending)?.start).toBe(2n);
});

// createGroup replaces a live sequence, as Rust's create_group does: a subscriber that took the
// first copy is not handed the key again, and a later reader gets the replacement.
test("createGroup replaces a live sequence", async () => {
	const producer = hooks.pendingTrack("test");
	const track = producer.subscribe();

	const first = hooks.createEmpty(producer, 7n);
	first.writeFrame(textFrame("first", Timestamp.fromMillis(Number(first.start))));
	first.finish();
	const got = await track.recvGroup();
	expect(got?.start).toBe(7n);
	expect(await got?.readFrame().then(frameText)).toBe("first");

	const second = hooks.createEmpty(producer, 7n);
	second.writeFrame(textFrame("second", Timestamp.fromMillis(Number(second.start))));
	second.finish();
	const late = await producer.subscribe().recvGroup();
	expect(late?.start).toBe(7n);
	expect(await late?.readFrame().then(frameText)).toBe("second");

	// An aborted incarnation is replaced the same way: the retry serves the sequence fresh.
	const aborted = hooks.createEmpty(producer, 8n);
	hooks.abortGroup(aborted, new Error("upstream reset"));

	const retry = hooks.createEmpty(producer, 8n);
	retry.writeFrame(textFrame("retry", Timestamp.fromMillis(Number(retry.start))));
	retry.finish();

	const next = await track.recvGroup();
	expect(next?.start).toBe(8n);
	expect(await next?.readFrame().then(frameText)).toBe("retry");
});

// A replaced group still open leaves the cache, yet the track's teardown still ends it for the
// reader draining it, as it ends a cached one.
test("aborting the track ends a replaced group a reader holds", async () => {
	const producer = hooks.pendingTrack("test");
	const track = producer.subscribe();

	const old = hooks.createEmpty(producer, 7n);
	old.writeFrame(textFrame("old", Timestamp.fromMillis(Number(old.start))));
	const draining = await track.recvGroup();
	expect(draining?.start).toBe(7n);
	expect((await draining?.readFrame())?.payload).toBeDefined();

	hooks.createEmpty(producer, 7n).finish();
	hooks.abortTrack(producer, new Error("gone"));
	await expect(draining?.readFrame()).rejects.toThrow("gone");
});

// A beyond-cap group outlives a clean close for a later widening, so the subscriber
// leaving is what releases it: widening after close() finds nothing.
test("closing the subscriber releases a group retained across a clean close", async () => {
	const producer = new TrackProducer("test", {});
	const track = producer.subscribe(withMax({ delay: { max: Duration.millis(5000) } }));

	track.withRange({ end: { excluded: 1n } });
	hooks.createEmpty(producer, 1n).finish();

	const pending = track.recvGroup();
	expect(await Promise.race([pending, Promise.resolve("pending")])).toBe("pending");

	producer.finish();
	producer.close();
	expect(await pending).toBeUndefined();

	track.close();
	track.withRange({});
	expect(await track.recvGroup()).toBeUndefined();
});

// Same, but with the producer still live: the first close() must also clear the
// buffer, or the parked group re-parks on wake and the read hangs forever.
test("closing the subscriber releases a recvGroup parked while the producer is live", async () => {
	const producer = new TrackProducer("test", {});
	const track = producer.subscribe();

	track.withRange({ end: { excluded: 1n } });
	hooks.createEmpty(producer, 1n);

	const pending = track.recvGroup();
	expect(await Promise.race([pending, Promise.resolve("pending")])).toBe("pending");

	track.close();
	expect(await pending).toBeUndefined();
});

// The ordered cursor reads in key order and the arrival cursor in the subscription's Group Order,
// each from what it holds, whichever group arrived first. Mirrors the Rust
// `ordered_and_arrival_cursors_are_independent`.
test.each([
	["descending", 5n],
	["ascending", 3n],
] as const)("the ordered and arrival cursors are independent (%s)", async (order, first) => {
	for (const arrivals of [
		[5n, 3n],
		[3n, 5n],
	]) {
		const producer = hooks.pendingTrack("test");
		const ordered = producer.subscribe(everyRange({ ranges: [{}] }, { order })).ordered();
		const arrival = producer.subscribe(everyRange({ ranges: [{}] }, { order }));
		for (const key of arrivals) hooks.createEmpty(producer, key);
		expect((await ordered.nextGroup())?.start).toBe(3n);
		expect((await arrival.recvGroup())?.start).toBe(first);
		producer.finish();
		producer.close();
	}
});

// Both cursors draw from one buffer, so interleaving them produces a stream in neither
// order. The first group read commits the subscription; the other order is refused.
test("the first group read commits the cursor and refuses the other order", async () => {
	const producer = hooks.pendingTrack("test");

	// An arrival read commits to arrival order; ordered() is refused afterwards.
	const arrival = producer.subscribe({ ranges: [{}] });
	hooks.createEmpty(producer, 5n);
	expect((await arrival.recvGroup())?.start).toBe(5n);
	expect(() => arrival.ordered()).toThrow("arrival order");

	// The commitment refuses the other cursor without poisoning this one: a late
	// lower sequence still flows in arrival order.
	hooks.createEmpty(producer, 3n);
	expect((await arrival.recvGroup())?.start).toBe(3n);

	// The other direction: ordered() takes the subscription and arrival reads throw.
	const inert = producer.subscribe({ ranges: [{}] });
	const ordered = inert.ordered();
	expect(inert.recvGroup()).rejects.toThrow("sequence order");
	expect(() => inert.ordered()).toThrow("sequence order");
	expect((await ordered.nextGroup())?.start).toBe(3n);
	expect((await ordered.nextGroup())?.start).toBe(5n);
});

// Datagrams are a separate cursor on either handle, so reading them must not commit

test("nextGroup returns undefined when track closes", async () => {
	const producer = new TrackProducer("test", {});
	const track = producer.subscribe().ordered();
	producer.finish();
	producer.close();
	expect(await track.nextGroup()).toBeUndefined();
});

// A clean close ends a pending ordered read without erasing beyond-cap frames.
test("a closed track still delivers a group parked above the cap once the cap is raised", async () => {
	const producer = hooks.pendingTrack("test");
	const track = producer.subscribe({ ranges: [{}] }).ordered();

	for (let key = 0n; key < 3n; key++) {
		const group = hooks.createEmpty(producer, key);
		group.writeFrame(textFrame(`frame-${key}`, Timestamp.fromMillis(Number(group.start))));
		group.finish();
	}

	track.withRange({ end: { excluded: 2n } });
	expect((await track.nextGroup())?.start).toBe(0n);
	expect((await track.nextGroup())?.start).toBe(1n);

	// Group 2 parks while open; a clean close completes the current range.
	const parked = track.nextGroup();
	producer.finish();
	producer.close();
	expect(await parked).toBeUndefined();

	// Raising the cap after close releases the buffered group, frames intact.
	track.withRange({ end: { excluded: 3n } });
	const released = await track.nextGroup();
	expect(released?.start).toBe(2n);
	expect(await released?.readFrame().then(frameText)).toBe("frame-2");

	// Drained and closed: now it's finished.
	expect(await track.nextGroup()).toBeUndefined();
});

// 0 is the only encoding for "nothing produced"; an abort declares no boundary at all.
test("end is group 0 for an empty track and undefined after an abort", async () => {
	const empty = new TrackProducer("test", {});
	const emptyTrack = empty.subscribe();
	empty.finish();
	empty.close();
	expect(hooks.subscriberEnd(emptyTrack)).toEqual({ group: 0n, frame: 0 });

	const aborted = new TrackProducer("test", {});
	const abortedTrack = aborted.subscribe();
	hooks.abortTrack(aborted, new Error("boom"));
	expect(hooks.subscriberEnd(abortedTrack)).toBeUndefined();
});

test("readFrame does not livelock when a sole group finishes before the next arrives", async () => {
	const producer = hooks.pendingTrack("test");
	const track = producer.subscribe().ordered();

	// A group is appended then finished empty while the track stays open. A finished group's
	// readable() resolves immediately, so the reader must not busy-wait on it (which would starve the
	// macrotask queue and never observe the next group).
	const g0 = hooks.appendNext(producer);
	g0.finish();

	// The next group arrives in a later host task; if the reader livelocks on microtasks it never runs.
	void yieldNow().then(() => {
		const g1 = hooks.appendNext(producer);
		g1.writeFrame(textFrame("hello", Timestamp.fromMillis(Number(g1.start))));
		g1.finish();
		producer.finish();
		producer.close();
	});

	expect(await track.readFrame().then(frameText)).toBe("hello");
}, 2000);

// The IETF publisher resolves Largest Object from this, so it has to name a frame, not just
// a group: a filter is applied down to the object.
test("largest names the newest frame written", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI });
	const subscriber = producer.subscribe(withMax({ delay: { max: Duration.millis(1_000) } }));

	// Nothing published yet, so the first read waits.
	expect(producer.largest()).toBeUndefined();
	const initial = subscriber.largest();
	expect(await Promise.race([initial.then(() => "ready"), Promise.resolve("pending")])).toBe("pending");

	const first = hooks.appendNext(producer);
	first.writeFrame({ payload: enc.encode("a"), timestamp: Timestamp.fromMillis(0) });
	first.writeFrame({ payload: enc.encode("b"), timestamp: Timestamp.fromMillis(1) });
	expect(await initial).toEqual({ group: 0n, frame: 1 });
	// The producer's getter holds no cursor, so every caller reads the same edge.
	expect(producer.largest()).toEqual({ group: 0n, frame: 1 });
	expect(producer.largest()).toEqual({ group: 0n, frame: 1 });
	first.finish();

	// A new group raises the largest at its head before any frame, so its first frame names
	// nothing newer.
	const second = hooks.appendNext(producer);
	expect(await subscriber.largest()).toEqual({ group: 1n, frame: 0 });

	second.writeFrame({ payload: enc.encode("c"), timestamp: Timestamp.fromMillis(1000) });
	let advanced = false;
	const next = subscriber.largest().then((largest) => {
		advanced = true;
		return largest;
	});
	await settle();
	expect(advanced).toBe(false);
	second.writeFrame({ payload: enc.encode("d"), timestamp: Timestamp.fromMillis(1001) });
	expect(await next).toEqual({ group: 1n, frame: 1 });
	second.finish();

	// Reading a group does not move the edge: it is what the track produced, not what is left.
	await subscriber.recvGroup();
	const ended = subscriber.largest();
	producer.finish();
	producer.close();
	expect(await ended).toBeUndefined();
});

// A subscriber that arrives after the frames were written reads mirrors. largest is the
// last frame successfully written, even after an overflow aborts the group.
test("largest ends at the declared end while the producer stays open", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI });
	const subscriber = producer.subscribe();

	const group = hooks.appendNext(producer);
	group.writeFrame({ payload: enc.encode("a"), timestamp: Timestamp.fromInstant(now()) });
	expect(await subscriber.largest()).toEqual({ group: 0n, frame: 0 });

	// The end is reached, but the open group can still raise the largest.
	producer.finishAt({ group: 1n, frame: 0 });
	const ended = subscriber.largest();
	expect(await Promise.race([ended.then(() => "ready"), Promise.resolve("pending")])).toBe("pending");

	group.finish();
	expect(await ended).toBeUndefined();
	producer.finish();
	producer.close();
});

test("skipping the largest settles the reader at the declared end", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI });
	const subscriber = producer.subscribe();
	const group = hooks.appendNext(producer);
	group.writeFrame({ payload: enc.encode("a"), timestamp: Timestamp.fromInstant(now()) });
	producer.finishAt({ group: 1n, frame: 0 });
	expect(await subscriber.largest()).toEqual({ group: 0n, frame: 0 });
	const ended = subscriber.largest();
	expect(await isPending(ended)).toBe(true);

	try {
		group.skip();
		expect(await isPending(ended)).toBe(false);
		expect(await ended).toBeUndefined();
	} finally {
		producer.close();
	}
});

// Every sequence below a reached end already raised the largest, so a late group below it
// changes nothing, and the ended stream stays ended.
test("a late group below the largest changes nothing", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI });
	const subscriber = producer.subscribe();

	const framed = hooks.createEmpty(producer, 2n);
	framed.writeFrame({ payload: enc.encode("a"), timestamp: Timestamp.fromMillis(2) });
	framed.finish();
	const empty = hooks.createEmpty(producer, 5n);
	empty.finish();
	producer.finishAt({ group: 6n, frame: 0 });

	expect(await subscriber.largest()).toEqual({ group: 5n, frame: 0 });
	expect(await subscriber.largest()).toBeUndefined();

	// Late content below the end is still admitted; it just isn't the largest.
	const late = hooks.createEmpty(producer, 4n);
	late.writeFrame({ payload: enc.encode("b"), timestamp: Timestamp.fromMillis(4) });
	expect(await subscriber.largest()).toBeUndefined();
	expect(await producer.subscribe().largest()).toEqual({ group: 5n, frame: 0 });
	producer.finish();
	producer.close();
});

// An aborted largest group can still be recreated, so the stream stays open past the end
// until a copy of it closes cleanly, and the recreated frames are reported before it ends.
test("a recreated largest group is reported before the end", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI });
	const subscriber = producer.subscribe();
	// The recreated group carries the same content, timestamps included.
	const timestamp = Timestamp.fromInstant(now());
	const first = hooks.createEmpty(producer, 0n);
	first.writeFrame({ payload: enc.encode("a"), timestamp });
	hooks.abortGroup(first, new Error("cut"));
	producer.finishAt({ group: 1n, frame: 0 });

	expect(await subscriber.largest()).toEqual({ group: 0n, frame: 0 });
	let advanced = false;
	const next = subscriber.largest().then((largest) => {
		advanced = true;
		return largest;
	});
	await settle();
	expect(advanced).toBe(false);

	const again = hooks.createEmpty(producer, 0n);
	for (const payload of ["a", "b"]) again.writeFrame({ payload: enc.encode(payload), timestamp });
	expect(await next).toEqual({ group: 0n, frame: 1 });
	again.finish();
	expect(await subscriber.largest()).toBeUndefined();
	producer.finish();
	producer.close();
});

/** Write untimed group `sequence` with `frames` frames, left open. */
function framedGroup(producer: TrackProducer, key: bigint, frames: number): GroupProducer {
	const group = hooks.createEmpty(producer, key);
	for (let i = 0; i < frames; i++)
		group.writeFrame({ payload: enc.encode("x"), timestamp: Timestamp.unscaled(group.start) });
	return group;
}

/** Whether `promise` is still pending once queued work settles. */
async function isPending(promise: Promise<unknown>): Promise<boolean> {
	let settled = false;
	void promise.then(
		() => (settled = true),
		() => (settled = true),
	);
	await settle();
	return !settled;
}

// The largest reports only while it is within the bounds: a cap below it or a floor above it
// reports nothing, rather than a cached group standing in for it.
test("largest reports only within the bounds", async () => {
	const producer = new TrackProducer("test", {});
	for (let key = 0n; key < 6n; key++) framedGroup(producer, key, 2);

	const capped = producer.subscribe().withRange({ end: { excluded: 3n } });
	expect(await isPending(capped.largest())).toBe(true);

	// An inclusive cap reports the group it names.
	const ordered = producer
		.subscribe()
		.ordered()
		.withRange({ end: { included: 5n } });
	expect(await ordered.largest()).toEqual({ group: 5n, frame: 1 });

	const floored = producer.subscribe().withRange({ start: { included: 8n } });
	const next = floored.largest();
	expect(await isPending(next)).toBe(true);
	framedGroup(producer, 8n, 0);
	expect(await next).toEqual({ group: 8n, frame: 0 });
	producer.finish();
	producer.close();
});

// Moving the bounds wakes a pending read, which reports the largest once it is within them;
// bounds that leave it where it was report nothing new.
test("largest follows the bounds as they move", async () => {
	const producer = new TrackProducer("test", {});
	for (let key = 0n; key < 6n; key++) framedGroup(producer, key, 1);

	const reader = producer
		.subscribe()
		.ordered()
		.withRange({ end: { excluded: 3n } });
	let next = reader.largest();
	expect(await isPending(next)).toBe(true);
	reader.withRange({});
	expect(await next).toEqual({ group: 5n, frame: 0 });

	next = reader.largest();
	expect(await isPending(next)).toBe(true);
	reader.withRange({ end: { excluded: 2n } });
	expect(await isPending(next)).toBe(true);

	// Lifting it again leaves the last report standing.
	reader.withRange({});
	expect(await isPending(next)).toBe(true);
	framedGroup(producer, 6n, 0);
	expect(await next).toEqual({ group: 6n, frame: 0 });
	reader.withRange({ start: { included: 3n } });
	expect(await isPending(reader.largest())).toBe(true);
	producer.finish();
	producer.close();
});

// Once the stream ended, widening the bounds over a largest it never reported does not bring
// it back.
test("largest stays ended when the bounds widen", async () => {
	const producer = new TrackProducer("test", {});
	framedGroup(producer, 5n, 1).finish();
	producer.finish();
	producer.close();

	const reader = producer.subscribe().withRange({ end: { excluded: 3n } });
	expect(await reader.largest()).toBeUndefined();
	reader.withRange({});
	expect(await reader.largest()).toBeUndefined();
});

// A reader that starts at the largest group while it is still empty is at the live edge: it
// gets that group, which ends with nothing, then the next one.
test("a live-edge reader starts on an empty largest group", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const first = hooks.appendNext(producer);
	first.writeFrame({ payload: enc.encode("a"), timestamp: Timestamp.fromMillis(0) });
	first.finish();
	const empty = hooks.appendNext(producer);

	const reader = producer.subscribe(withMax({ order: "ascending", delay: { max: Duration.millis(30_000) } }));
	const edge = await reader.largest();
	expect(edge).toEqual({ group: 1n, frame: 0 });
	reader.withRange({ start: { included: edge?.group ?? 0n } });

	empty.finish();
	const next = hooks.appendNext(producer);
	next.writeFrame({ payload: enc.encode("b"), timestamp: Timestamp.fromMillis(2) });

	const group = await reader.recvGroup();
	expect(group?.start).toBe(1n);
	expect(await group?.readFrame()).toBeUndefined();
	const after = await reader.recvGroup();
	expect(after?.start).toBe(2n);
	expect(await after?.readFrame()).toBeDefined();
	producer.finish();
	producer.close();
});

test("largest survives a mirror replay of a group with a shed front", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI });

	const group = hooks.appendNext(producer);
	for (let i = 0; i < 40; i++) {
		group.writeFrame({ payload: new Uint8Array(1024 * 1024), timestamp: Timestamp.fromInstant(now()) });
	}

	// Subscribing now replays into a fresh sink; shedding leaves the absolute live edge intact.
	const late = producer.subscribe();
	expect(await late.largest()).toEqual({ group: 0n, frame: 40 - 1 });

	producer.finish();
	producer.close();
});

test("group ranges preserve progress and spell out inclusion", async () => {
	const producer = hooks.pendingTrack("test");
	const track = producer.subscribe({ ranges: [{}] }).withRange({ start: { included: 1n }, end: { included: 1n } });
	for (let key = 0n; key < 4n; key++) hooks.createEmpty(producer, key);
	expect(track.tryRecvGroup()?.start).toBe(1n);
	expect(track.tryRecvGroup()).toBeUndefined();
	track.withRange({ start: { included: 1n }, end: { excluded: 3n } });
	expect(track.tryRecvGroup()?.start).toBe(2n);
	expect(track.tryRecvGroup()).toBeUndefined();
	track.withRange({ start: { included: 1n } });
	expect(track.tryRecvGroup()?.start).toBe(3n);
	track.close();
});

// Mirrors the Rust `a_lowered_range_reoffers_the_unread_cached_groups`.
test("a lowered range re-offers the unread cached groups", () => {
	const producer = hooks.pendingTrack("test");
	const track = producer.subscribe({ ranges: [{}] }).withRange({ start: { included: 10n } });
	for (const key of [5n, 6n, 10n]) hooks.createEmpty(producer, key);
	expect(track.tryRecvGroup()?.start).toBe(10n);
	expect(track.tryRecvGroup()).toBeUndefined();

	track.withRange({ start: { included: 6n } });
	expect(track.tryRecvGroup()?.start).toBe(6n);
	track.withRange({ end: { included: 5n } });
	expect(track.tryRecvGroup()?.start).toBe(5n);
	track.withRange({});
	expect(track.tryRecvGroup()).toBeUndefined();
	hooks.createEmpty(producer, 11n);
	expect(track.tryRecvGroup()?.start).toBe(11n);
	track.close();
});

test("a lowered range withholds a cached cut until recreated", () => {
	const producer = hooks.pendingTrack("test");
	const track = producer.subscribe({ ranges: [{}] }).withRange({ start: { included: 1n } });
	const cut = hooks.createEmpty(producer, 0n);
	const error = new StreamError(StreamCode.app(6), { message: "cut" });
	hooks.abortGroup(cut, error);
	hooks.createEmpty(producer, 1n);
	expect(track.tryRecvGroup()?.start).toBe(1n);

	track.withRange({});
	expect(track.tryRecvGroup()).toBeUndefined();
	hooks.createEmpty(producer, 0n).finish();
	expect(track.tryRecvGroup()?.start).toBe(0n);
	track.close();
	producer.finish();
	producer.close();
});

test("a lowered range still re-offers after the producer closes", () => {
	const producer = hooks.pendingTrack("test");
	const track = producer.subscribe({ ranges: [{}] }).withRange({ start: { included: 1n } });
	for (const key of [0n, 1n]) hooks.createEmpty(producer, key).finish();
	expect(track.tryRecvGroup()?.start).toBe(1n);
	producer.finish();
	producer.close();

	track.withRange({});
	expect(track.tryRecvGroup()?.start).toBe(0n);
	expect(hooks.tryRecvGroup(track, false)).toEqual({ kind: "done" });
	track.close();
});

for (const abort of [undefined, new Error("gone")]) {
	test(`a lowered range offers nothing to a reader that ${abort ? "aborted" : "closed"}`, () => {
		const producer = new TrackProducer("test", {});
		const track = producer.subscribe({ ranges: [{}] }).withRange({ start: { included: 1n } });
		for (const key of [0n, 1n]) hooks.createEmpty(producer, key);
		expect(track.tryRecvGroup()?.start).toBe(1n);
		track.close(abort);

		track.withRange({});
		expect(hooks.tryRecvGroup(track, false)).toEqual(abort ? { kind: "error", error: abort } : { kind: "done" });
		producer.finish();
		producer.close();
	});
}

test("malformed group bounds do not partially advance the cursor", () => {
	const producer = new TrackProducer("test", {});
	const track = producer.subscribe({ ranges: [{}] });
	hooks.createEmpty(producer, 0n);
	expect(() => track.withRange({ start: { included: 3n }, end: { excluded: -1n } })).toThrow();
	expect(track.tryRecvGroup()?.start).toBe(0n);
	track.close();
});

test("finishAt declares an end ahead of the live edge without ending the track", async () => {
	const producer = hooks.pendingTrack("test");
	const track = producer.subscribe({ ranges: [{}] });
	hooks.createEmpty(producer, 5n);
	const first = await track.recvGroup();
	expect(first?.start).toBe(5n);

	producer.finishAt({ group: 8n, frame: 0 });
	expect(hooks.subscriberEnd(track)).toEqual({ group: 8n, frame: 0 });
	expect(await track.finished()).toEqual({ group: 8n, frame: 0 });

	// Not terminal: groups below the end still arrive, including a straggler.
	const late = hooks.createEmpty(producer, 7n);
	late.finish();
	const straggler = hooks.createEmpty(producer, 6n);
	straggler.finish();
	expect((await track.recvGroup())?.start).toBe(7n);
	expect((await track.recvGroup())?.start).toBe(6n);

	// A clean close keeps the declared end rather than the live edge.
	producer.finish();
	producer.close();
	expect(await track.recvGroup()).toBeUndefined();
	expect(hooks.subscriberEnd(track)).toEqual({ group: 8n, frame: 0 });

	// A late subscriber sees the same end.
	expect(hooks.subscriberEnd(producer.subscribe())).toEqual({ group: 8n, frame: 0 });
});

for (const ordered of [false, true]) {
	test(`a ${ordered ? "sequence" : "arrival"} reader ends at the declared boundary before closure`, async () => {
		const producer = hooks.pendingTrack("test");
		const subscriber = producer.subscribe({ ranges: [{}] });
		const track = ordered ? subscriber.ordered() : subscriber;
		const receive = () => ("nextGroup" in track ? track.nextGroup() : track.recvGroup());
		try {
			producer.finishAt({ group: 3n, frame: 0 });
			const waiting = receive();
			const group = hooks.createEmpty(producer, 2n);
			group.writeFrame(textFrame("tail", Timestamp.fromMillis(Number(group.start))));
			const received = await waiting;
			expect(received?.start).toBe(2n);
			expect(await received?.readFrame().then(frameText)).toBe("tail");

			// Groups 0 and 1 are missing and the last group is still open. Neither
			// prevents a reader ending, but closure and its abort remain separate.
			let ended = false;
			const end = receive().then((value) => {
				ended = true;
				expect(value).toBeUndefined();
			});
			await Promise.resolve();
			await Promise.resolve();
			expect(ended).toBe(true);
			await end;
			expect(track.closed.peek()).toBeUndefined();

			const aborted = new Error("cut off");
			hooks.abortTrack(producer, aborted);
			await expect(receive()).rejects.toThrow("cut off");
			await expect(received?.readFrame().then(frameText) ?? Promise.resolve()).rejects.toThrow("cut off");
		} finally {
			producer.finish();
			producer.close();
			track.close();
		}
	});
}

test("finished rejects when the track aborts or closes without an end", async () => {
	const aborted = new TrackProducer("test", {});
	const pending = aborted.subscribe().finished();
	hooks.abortTrack(aborted, new Error("boom"));
	await expect(pending).rejects.toThrow("boom");

	const producer = new TrackProducer("test", {});
	const track = producer.subscribe();
	track.close();
	await expect(track.finished()).rejects.toThrow();

	// A clean close is an end, so it resolves.
	const clean = new TrackProducer("test", {});
	const reader = clean.subscribe();
	hooks.appendNext(clean).finish();
	clean.finish();
	clean.close();
	expect(await reader.finished()).toEqual({ group: 1n, frame: 0 });
});

// Rust applies the pool's idle expiry with `max_age: None` too: no publisher limit only
// removes the media-time clamp, never the wall-clock bound on memory.
test("no publisher limit still ages idle groups out", async () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("unlimited", { timescale: Timescale.MILLI, maxAge: null });
	try {
		const source = hooks.appendNext(producer);
		source.writeFrame(textFrame("old", Timestamp.fromMillis(Number(source.start))));
		source.finish();
		clock.set(10_000 + CACHE_WINDOW_MS - 1_000);
		hooks.appendNext(producer);
		const within = producer.subscribe(withMax({ order: "ascending", delay: { max: Duration.millis(100_000) } }));
		expect(await (await within.recvGroup())?.readFrame().then(frameText)).toBe("old");
		within.close();

		// The read was an access, as in Rust: past the write's window, the group stays. Taking it
		// again is another access.
		clock.set(10_000 + CACHE_WINDOW_MS + 1_000);
		const read = producer.subscribe(withMax({ order: "ascending", delay: { max: Duration.millis(100_000) } }));
		expect(read.tryRecvGroup()?.start).toBe(0n);
		read.close();

		// Past that delivery's window, a subscribe's own scan reclaims it.
		clock.set(10_000 + 2 * CACHE_WINDOW_MS + 2_000);
		const after = producer.subscribe(withMax({ order: "ascending", delay: { max: Duration.millis(100_000) } }));
		expect(after.tryRecvGroup()?.start).toBe(1n);
		expect(after.tryRecvGroup()).toBeUndefined();
		after.close();
	} finally {
		producer.finish();
		producer.close();
	}
});

test("a live track does not pin an aborted newest group", () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI });
	try {
		const good = hooks.appendNext(producer);
		good.writeFrame(textFrame("snapshot", Timestamp.fromMillis(0)));
		good.finish();
		const reset = hooks.appendNext(producer);
		reset.writeFrame(textFrame("partial", Timestamp.fromMillis(1)));
		hooks.abortGroup(reset, new Error("reset"));

		clock.set(10_000 + CACHE_WINDOW_MS + CACHE_WINDOW_MS / 8);
		const late = producer.subscribe(withMax({ delay: { max: Duration.millis(100_000) } }));
		expect(late.tryRecvGroup()).toBeUndefined();
		late.close();
	} finally {
		producer.finish();
		producer.close();
	}
});

test("closing a track keeps an idle newest group for subscribers to drain", async () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("catalog", { timescale: Timescale.MILLI });
	const subscriber = producer.subscribe(withMax({ delay: { max: Duration.millis(100_000) } }));
	const snapshot = hooks.appendNext(producer);
	snapshot.writeFrame(textFrame("snapshot", Timestamp.fromMillis(Number(snapshot.start))));
	snapshot.finish();

	// Idle well past the window, but protected while the track is live.
	clock.set(10_000 + CACHE_WINDOW_MS + CACHE_WINDOW_MS / 8);
	producer.finish();
	producer.close();
	expect(await (await subscriber.recvGroup())?.readFrame().then(frameText)).toBe("snapshot");
	expect(await subscriber.recvGroup()).toBeUndefined();

	// The close restarted its window, which now runs out like any other.
	clock.set(10_000 + 2 * (CACHE_WINDOW_MS + CACHE_WINDOW_MS / 8));
	const late = producer.subscribe(withMax({ delay: { max: Duration.millis(100_000) } }));
	expect(late.tryRecvGroup()).toBeUndefined();
	late.close();
});

test("a late subscriber to a closed unlimited track is released once the cache ages out", async () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("unlimited", { timescale: Timescale.MILLI });
	const source = hooks.appendNext(producer);
	source.writeFrame(textFrame("last", Timestamp.fromMillis(Number(source.start))));
	source.finish();
	producer.finish();
	producer.close();

	// Counts the map entries subscribing leaves behind, rather than the heap: any entry
	// keyed by the subscriber that outlives the cache window would pin it. Only an object key
	// can be, so the subscriber's own ranges, keyed by number, don't count.
	const added: [Map<unknown, unknown>, unknown][] = [];
	const set = Map.prototype.set;
	const spy = spyOn(Map.prototype, "set").mockImplementation(function (this: Map<unknown, unknown>, key, value) {
		added.push([this, key]);
		return set.call(this, key, value);
	});
	let subscriber: ReturnType<TrackProducer["subscribe"]>;
	try {
		subscriber = producer.subscribe();
	} finally {
		spy.mockRestore();
	}

	const group = await subscriber.recvGroup();
	expect(await group?.readFrame().then(frameText)).toBe("last");
	expect(await subscriber.recvGroup()).toBeUndefined();
	subscriber.close();

	// A closed track protects nothing, so the next scan past the window reclaims it all.
	clock.set(10_000 + CACHE_WINDOW_MS + 200);
	producer.subscribe().close();
	expect(added.filter(([map, key]) => typeof key === "object" && map.has(key)).length).toBe(0);
});

test("an abort keeps finished groups for a slow reader, then reports it", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(10_000) });
	const arrival = producer.subscribe(withMax({ order: "ascending", delay: { max: Duration.millis(10_000) } }));
	const ordered = producer
		.subscribe(withMax({ order: "ascending", delay: { max: Duration.millis(10_000) } }))
		.ordered();
	for (let i = 0; i < 2; i++) {
		const group = hooks.appendNext(producer);
		group.writeFrame(textFrame(`g${i}`, Timestamp.fromMillis(Number(group.start))));
		group.finish();
	}
	hooks.appendNext(producer).writeFrame(textFrame("open", Timestamp.fromMillis(2)));
	const boom = new Error("boom");
	hooks.abortTrack(producer, boom);

	for (const next of [() => arrival.recvGroup(), () => ordered.nextGroup()]) {
		for (let i = 0; i < 2; i++) {
			const group = await next();
			expect(group?.start).toBe(BigInt(i));
			expect(await group?.readFrame().then(frameText)).toBe(`g${i}`);
		}
		// The open group nobody will finish is not handed out.
		await expect(next()).rejects.toBe(boom);
	}
});

test("an abort after the declared end settles ends clean", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(10_000) });
	const arrival = producer.subscribe(withMax({ order: "ascending", delay: { max: Duration.millis(10_000) } }));
	const ordered = producer
		.subscribe(withMax({ order: "ascending", delay: { max: Duration.millis(10_000) } }))
		.ordered();
	for (let i = 0; i < 2; i++) {
		const group = hooks.appendNext(producer);
		group.writeFrame(textFrame(`g${i}`, Timestamp.fromMillis(Number(group.start))));
		group.finish();
	}
	producer.finishAt({ group: 2n, frame: 0 });
	hooks.abortTrack(producer, new Error("boom"));

	for (const next of [() => arrival.recvGroup(), () => ordered.nextGroup()]) {
		expect((await next())?.start).toBe(0n);
		expect((await next())?.start).toBe(1n);
		expect(await next()).toBeUndefined();
	}
});

test("a settled end survives a late group and an abort", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI });
	const subscriber = producer.subscribe();
	const last = hooks.createEmpty(producer, 5n);
	last.finish();
	producer.finishAt({ group: 6n, frame: 0 });
	await settle();
	expect(producer.closed.peek()).toBeNull();

	hooks.createEmpty(producer, 4n);
	hooks.abortTrack(producer, new Error("boom"));
	expect(producer.closed.peek()).toBeNull();
	expect((await subscriber.recvGroup())?.start).toBe(5n);
	// The abort cut nothing the end promised, so the subscriber ends cleanly.
	expect(await subscriber.recvGroup()).toBeUndefined();
});

// As in Rust, an evicted group no longer holds the end open.
test("closed settles once the cache evicts the last open group below the end", async () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI });
	const open = hooks.appendNext(producer);
	open.writeFrame(textFrame("open", Timestamp.fromMillis(0)));
	const last = hooks.appendNext(producer);
	last.writeFrame(textFrame("last", Timestamp.fromMillis(1)));
	last.finish();
	producer.finish();
	await settle();
	expect(producer.closed.peek()).toBeUndefined();

	await clock.advanceTo(10_000 + CACHE_WINDOW_MS + SWEEP_LAG_MS);
	await settle();
	expect(open.closed.peek()).toMatchObject({ code: StreamCode.Evicted });
	expect(producer.closed.peek()).toBeNull();
});

// As in Rust, a group its producer aborted unfinished holds a later end open even once the cache
// reclaims it, so a track abort after the end cuts the track off.
test("a group aborted before the end is declared still holds it once reclaimed", async () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI });
	const head = hooks.appendNext(producer);
	head.writeFrame(textFrame("head", Timestamp.fromMillis(0)));
	const last = hooks.appendNext(producer);
	last.writeFrame(textFrame("last", Timestamp.fromMillis(1)));
	last.finish();
	head.abort();
	await clock.advanceTo(10_000 + CACHE_WINDOW_MS + SWEEP_LAG_MS);
	await settle();
	expect(keeps(producer, 0n)).toBe(false);

	producer.finishAt({ group: 2n, frame: 0 });
	await settle();
	expect(producer.closed.peek()).toBeUndefined();
	const abort = new Error("boom");
	hooks.abortTrack(producer, abort);
	expect(producer.closed.peek()).toBe(abort);
});

// How a read that took everything ends: "clean", "error", or "open" while it waits.
function ending(subscriber: Subscriber): string {
	try {
		if (subscriber.tryRecvGroup()) return "group";
	} catch {
		return "error";
	}
	return subscriber.closed.peek() === undefined ? "open" : "clean";
}

// A lite-07 copy whose upstream answered from group 0 on.
function settlingCopy(): TrackProducer {
	const producer = receivedTrack();
	hooks.proveTrack(producer);
	hooks.startTrack(producer, { start: 0n, resolved: true });
	return producer;
}

// Declare the end past `last` and settle the wire, then abort the copy, or cut it off.
function settleThenAbort(producer: TrackProducer, last: bigint, cut = false): void {
	hooks.endTrack(producer, { group: last + 1n, frame: 0 });
	hooks.settleTail(producer);
	(cut ? hooks.cutTrack : hooks.abortTrack)(producer, new Error("boom"));
}

// Once the wire settled, an abort fails only the readers an unfinished group still concerns: one that
// starts past it, bounded or not, read all there was. A cut fails them all. Mirrors the Rust
// `a_received_end_settles_only_past_an_unfinished_group`.
test("a received end settles only past an unfinished group", async () => {
	for (const cut of [false, true]) {
		for (const evicts of [false, true]) {
			const clock = manualTime(10_000);
			const producer = settlingCopy();
			const early = producer.subscribe({ ranges: [{ start: 0n }] });
			framedGroup(producer, 0n, 1).abort();
			const joined = framedGroup(producer, 1n, 1);
			const late = producer.subscribe({ ranges: [LATEST_RANGE] });
			const bounded = producer.subscribe({ ranges: [{ start: 1n, end: 2n }] });
			joined.finish();
			const readers = [early, late, bounded];
			const read = readers.map((reader) => drainGroups(reader).includes(1n));
			expect(read).toEqual([true, true, true]);
			if (evicts) await clock.advanceTo(10_000 + CACHE_WINDOW_MS + SWEEP_LAG_MS);
			framedGroup(producer, 2n, 1).finish();
			for (const reader of readers) expect(drainGroups(reader)).toEqual([2n]);
			settleThenAbort(producer, 2n, cut);
			expect(producer.closed.peek()).toBeInstanceOf(Error);
			const end = cut ? "error" : "clean";
			expect([cut, evicts, ...readers.map(ending)]).toEqual([cut, evicts, "error", end, end]);
			for (const reader of readers) reader.close();
		}
	}
});

// A later reset resolved before the first: a viewer joining on the restored group drains whether the
// cache still holds it at the close or not. Mirrors the Rust `a_live_join_at_a_recovered_group_drains`.
test("a live join at a recovered group drains", async () => {
	for (const evicts of [false, true]) {
		const clock = manualTime(10_000);
		const producer = settlingCopy();
		framedGroup(producer, 0n, 1).abort();
		framedGroup(producer, 1n, 1).abort();
		framedGroup(producer, 1n, 1).finish();
		const reader = producer.subscribe({ ranges: [LATEST_RANGE] });
		expect(drainGroups(reader)).toEqual([1n]);
		if (evicts) {
			await clock.advanceTo(10_000 + CACHE_WINDOW_MS + SWEEP_LAG_MS);
			framedGroup(producer, 2n, 1).finish();
			expect(keeps(producer, 1n)).toBe(false);
			expect(drainGroups(reader)).toEqual([2n]);
		}
		settleThenAbort(producer, evicts ? 2n : 1n);
		expect([evicts, ending(reader)]).toEqual([evicts, "clean"]);
		reader.close();
	}
});

// A group header accounts for an arrival, but the group still has to finish, though the copy lost one
// before the join and delivered a newer one whole. Mirrors the Rust
// `a_live_join_still_fails_on_an_open_group_in_its_range`.
test("a live join still fails on an open group in its range", () => {
	const producer = settlingCopy();
	framedGroup(producer, 0n, 1).abort();
	framedGroup(producer, 1n, 1);
	const reader = producer.subscribe({ ranges: [LATEST_RANGE] });
	expect(drainGroups(reader)).toEqual([1n]);
	framedGroup(producer, 2n, 1).finish();
	expect(drainGroups(reader)).toEqual([2n]);
	settleThenAbort(producer, 2n);
	expect(ending(reader)).toBe("error");
	reader.close();
});

// A read that took the lost group is not past it, in key order either, though that read never goes back.
// Mirrors the Rust `a_received_end_settles_only_past_an_unfinished_group`.
test("an ordered read ends with the group it lost", () => {
	const producer = settlingCopy();
	const [early, late] = [0n, 1n].map((start) => producer.subscribe({ ranges: [{ start }] }).ordered());
	const read = (ordered: typeof early) => {
		const keys: (bigint | string)[] = [];
		try {
			for (let item = ordered.tryNextItem(); item; item = ordered.tryNextItem())
				if (item.kind === "group") keys.push(item.group.start);
		} catch {
			keys.push("error");
		}
		return keys;
	};
	const lost = framedGroup(producer, 0n, 1);
	expect(read(early)).toEqual([0n]);
	lost.abort();
	for (const key of [1n, 2n]) framedGroup(producer, key, 1).finish();
	expect([read(early), read(late)]).toEqual([
		[1n, 2n],
		[1n, 2n],
	]);
	settleThenAbort(producer, 2n);
	expect([read(early), read(late)]).toEqual([["error"], []]);
	early.close();
	late.close();
});

// A group the cache evicted before the read got to it is owed until a fill brings it back, so the copy
// failing first fails the read, though it starts past every unfinished group. Mirrors the Rust
// `Misses::unrecovered`.
test("a settled end is no end for a group a fill was bringing back", async () => {
	for (const asks of [true, false]) {
		const clock = manualTime(10_000);
		const producer = settlingCopy();
		const requests = producer.requests();
		framedGroup(producer, 0n, 1).abort();
		framedGroup(producer, 1n, 1).finish();
		const reader = producer.subscribe({ ranges: [{ start: 1n }] });
		await clock.advanceTo(10_000 + CACHE_WINDOW_MS + SWEEP_LAG_MS);
		framedGroup(producer, 2n, 1).finish();
		expect(keeps(producer, 1n)).toBe(false);
		if (asks) expect(drainGroups(reader)).toEqual([2n]);
		settleThenAbort(producer, 2n);
		if (!asks) expect(reader.tryRecvGroup()?.start).toBe(2n);
		expect([asks, ending(reader)]).toEqual([asks, "error"]);
		reader.close();
		requests.close();
	}
});

// Adjacent evicted groups are each judged under their own budget: a stale one says nothing of the older
// one beside it, which the read is still owed.
test("a settled end is no end for a fresh group beside a stale one", async () => {
	for (const [end, ends] of [
		[1n, "clean"],
		[2n, "error"],
	] as const) {
		const clock = manualTime(10_000);
		const producer = settlingCopy();
		framedGroup(producer, 0n, 1).abort();
		framedGroup(producer, 1n, 1).finish();
		// Nothing expires in the history range, and anything superseded does past it.
		const reader = producer.subscribe({ ranges: [{ start: 1n, end }, LATEST_RANGE] });
		expect(drainGroups(reader)).toEqual([1n]);
		for (const key of [2n, 3n, 4n]) framedGroup(producer, key, 1).finish();
		await clock.advanceTo(10_000 + CACHE_WINDOW_MS + SWEEP_LAG_MS);
		expect([2n, 3n, 4n].filter((key) => keeps(producer, key))).toEqual([4n]);
		settleThenAbort(producer, 4n);
		expect(reader.tryRecvGroup()?.start).toBe(4n);
		expect([end, ending(reader)]).toEqual([end, ends]);
		reader.close();
	}
});

// As in Rust, a reclaimed cut stops holding the end once its key resolves: a copy created again
// finishes, or the key is skipped or dropped for good.
test("a resolved cut releases the end", async () => {
	for (const resolve of ["refill", "skip", "drop"] as const) {
		for (const reclaimed of [false, true]) {
			const clock = manualTime(10_000);
			try {
				const producer = new TrackProducer("test", { timescale: Timescale.MILLI });
				const requests = producer.requests();
				const head = hooks.appendNext(producer);
				head.writeFrame(textFrame("head", Timestamp.fromMillis(0)));
				const last = hooks.appendNext(producer);
				last.writeFrame(textFrame("last", Timestamp.fromMillis(1)));
				last.finish();
				head.abort();
				if (reclaimed) await clock.advanceTo(10_000 + CACHE_WINDOW_MS + SWEEP_LAG_MS);
				expect([resolve, reclaimed, keeps(producer, 0n)]).toEqual([resolve, reclaimed, !reclaimed]);
				producer.finishAt({ group: 2n, frame: 0 });
				await settle();
				expect(producer.closed.peek()).toBeUndefined();

				if (resolve === "refill") {
					const refill = hooks.createEmpty(producer, 0n);
					refill.writeFrame(textFrame("refill", Timestamp.fromMillis(0)));
					refill.finish();
				} else if (resolve === "skip") requests.skipGroups(0n, 1n);
				else requests.dropGroups(0n, 1n);
				await settle();
				expect([resolve, reclaimed, producer.closed.peek()]).toEqual([resolve, reclaimed, null]);
				hooks.abortTrack(producer, new Error("boom"));
				expect(producer.closed.peek()).toBeNull();
				requests.close();
			} finally {
				clock.installed.close();
			}
		}
	}
});

// As in Rust, a cut resolved by a whole copy stays resolved once the cache lets that copy go.
test("a resolved cut outlives its copy", async () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI });
	const head = hooks.appendNext(producer);
	head.writeFrame(textFrame("head", Timestamp.fromMillis(0)));
	const last = hooks.appendNext(producer);
	last.writeFrame(textFrame("last", Timestamp.fromMillis(1)));
	last.finish();
	head.abort();
	const refill = hooks.createEmpty(producer, 0n);
	refill.writeFrame(textFrame("refill", Timestamp.fromMillis(0)));
	refill.finish();
	await clock.advanceTo(10_000 + CACHE_WINDOW_MS + SWEEP_LAG_MS);
	await settle();
	expect(hooks.cachedGroup(producer.subscribe(), 0n)).toBeUndefined();

	producer.finishAt({ group: 2n, frame: 0 });
	await settle();
	expect(producer.closed.peek()).toBeNull();
});

// As in Rust, a refill that starts past frame 0 restores less than the track promised, so the cut
// it answers still holds the end, and a later track abort cuts the track off.
test("a refill short of frame zero leaves the cut", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI });
	const head = hooks.appendNext(producer);
	head.writeFrame(textFrame("head", Timestamp.fromMillis(0)));
	const last = hooks.appendNext(producer);
	last.writeFrame(textFrame("last", Timestamp.fromMillis(1)));
	last.finish();
	head.abort();
	producer.finishAt({ group: 2n, frame: 0 });

	const tail = hooks.receiveGroup(producer, { start: 0n, offset: 1 });
	tail.writeFrame(textFrame("tail", Timestamp.fromMillis(0)));
	tail.finish();
	await settle();
	expect(producer.closed.peek()).toBeUndefined();
	const abort = new Error("boom");
	hooks.abortTrack(producer, abort);
	expect(producer.closed.peek()).toBe(abort);
});

// As in Rust, a refill of the group the end cuts inside restores it once it writes up to that end;
// one finished short of it still holds the end, so a track abort cuts the track off.
test("a refill reaching a mid-group end resolves the cut", async () => {
	for (const written of [2, 1]) {
		const producer = new TrackProducer("test", { timescale: Timescale.MILLI });
		const head = hooks.appendNext(producer);
		head.writeFrame(textFrame("a", Timestamp.fromMillis(0)));
		producer.finishAt({ group: 0n, frame: 2 });
		head.abort();
		await settle();
		expect(producer.closed.peek()).toBeUndefined();

		const refill = hooks.createEmpty(producer, 0n);
		for (const [index, payload] of ["a", "b"].slice(0, written).entries())
			refill.writeFrame(textFrame(payload, Timestamp.fromMillis(index)));
		refill.finish();
		await settle();
		if (written === 2) {
			expect(producer.closed.peek()).toBeNull();
			continue;
		}
		expect(producer.closed.peek()).toBeUndefined();
		const abort = new Error("boom");
		hooks.abortTrack(producer, abort);
		expect(producer.closed.peek()).toBe(abort);
	}
});

test("a late subscriber sees an abort after the legacy feed finished with a recovery open", () => {
	const producer = receivedTrack();
	const reader = producer.subscribe();
	hooks.receiveGroup(producer, { start: 0n, offset: 0, fill: Number.POSITIVE_INFINITY });
	hooks.endTrack(producer, { group: 1n, frame: 0 });
	hooks.settleTail(producer);
	hooks.finishReaders(producer);
	expect(reader.closed.peek()).toBeNull();

	const abort = new Error("revoked");
	hooks.abortTrack(producer, abort);
	expect(producer.closed.peek()).toBe(abort);
	expect(producer.subscribe().closed.peek()).toBe(abort);
});

test("finish is not terminal: closed settles once the groups below the end finish", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI });
	const subscriber = producer.subscribe();
	const group = hooks.appendNext(producer);
	group.writeFrame(textFrame("late", Timestamp.fromMillis(Number(group.start))));
	producer.finish();
	expect(producer.closed.peek()).toBeUndefined();

	// The group below the end is still writable after finish.
	group.writeFrame(textFrame("later", Timestamp.fromMillis(Number(group.start))));
	group.finish();
	await settle();
	expect(producer.closed.peek()).toBeNull();
	// Settled, not released: the producer keeps serving its cache.
	expect(hooks.trackReleased(producer).peek()).toBeUndefined();

	const read = await subscriber.recvGroup();
	expect(read?.start).toBe(0n);
	expect(await subscriber.recvGroup()).toBeUndefined();
	producer.close();
	expect(hooks.trackReleased(producer).peek()).toBeNull();
});

test("closed reports an abort before the end settles", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI });
	hooks.appendNext(producer).writeFrame(textFrame("open"));
	producer.finish();
	const abort = new Error("boom");
	hooks.abortTrack(producer, abort);
	expect(producer.closed.peek()).toBe(abort);
});

test("close without finish drops the track", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI });
	producer.writeFrame(textFrame("only"));
	producer.close();
	const closed = producer.closed.peek();
	expect(closed).toBeInstanceOf(Error);
	expect(closed?.name).toBe("Dropped");
});

test("an ended track's buffered groups age out for a stale subscriber", async () => {
	for (const abort of [undefined, new Error("boom")]) {
		const clock = manualTime(10_000);
		const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(30) });
		try {
			const stale = producer.subscribe(withMax({ delay: { max: Duration.millis(30) } }));
			const group = hooks.appendNext(producer);
			group.writeFrame(textFrame("x", Timestamp.fromMillis(Number(group.start))));
			group.finish();
			if (abort) hooks.abortTrack(producer, abort);
			else {
				producer.finish();
				producer.close();
			}

			// Nothing writes after close, so the pool's sweep reclaims it.
			await clock.advanceTo(10_000 + CACHE_WINDOW_MS + SWEEP_LAG_MS);
			if (abort) expect(() => stale.tryRecvGroup()).toThrow(abort);
			else expect(stale.tryRecvGroup()).toBeUndefined();
		} finally {
			producer.finish();
			producer.close();
			clock.installed.close();
		}
	}
});

test("an abort leaves a group already taken readable, then reports the abort", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(10_000) });
	const arrival = producer.subscribe(withMax({ delay: { max: Duration.millis(10_000) } }));
	const ordered = producer.subscribe(withMax({ delay: { max: Duration.millis(10_000) } })).ordered();
	hooks.appendNext(producer).writeFrame(textFrame("held"));
	const held = [await arrival.recvGroup(), await ordered.nextGroup()];
	const boom = new Error("boom");
	hooks.abortTrack(producer, boom);

	for (const group of held) {
		expect(group?.start).toBe(0n);
		expect(await group?.readFrame().then(frameText)).toBe("held");
		await expect(group?.readFrame()).rejects.toBe(boom);
	}
});

/** Every group a subscriber can take right now, by sequence. */
function drain(track: { tryRecvGroup(): GroupConsumer | undefined }): bigint[] {
	const keys: bigint[] = [];
	for (let group = track.tryRecvGroup(); group; group = track.tryRecvGroup()) keys.push(group.start);
	return keys;
}

/** A scale-less track holding `count` single-frame groups. */
function untimedTrack(count: number): TrackProducer {
	const producer = new TrackProducer("test", { maxAge: null });
	for (let i = 0; i < count; i++)
		producer.writeFrame({ payload: enc.encode(`${i}`), timestamp: Timestamp.unscaled(i) });
	return producer;
}

test("a frame whose timedness disagrees with its track is refused", async () => {
	const timed = new TrackProducer("timed", { timescale: Timescale.MILLI });
	const group = hooks.appendNext(timed);
	expect(() => group.writeFrame({ payload: enc.encode("x"), timestamp: Timestamp.unscaled(group.start) })).toThrow(
		TimestampMismatch,
	);
	group.writeFrame({ payload: enc.encode("x"), timestamp: Timestamp.fromMillis(1) });

	const untimed = new TrackProducer("untimed", {});
	const subscriber = untimed.subscribe();
	const other = hooks.appendNext(untimed);
	expect(() => other.writeFrame({ payload: enc.encode("x"), timestamp: Timestamp.fromMillis(1) })).toThrow(
		TimestampMismatch,
	);
	other.writeFrame({ payload: enc.encode("y"), timestamp: Timestamp.unscaled(other.start) });
	other.finish();

	// The scale-less frame reaches the subscriber as it was written: its key, no time filled in.
	const frame = await (await subscriber.recvGroup())?.readFrame();
	expect(frame && dec.decode(frame.payload)).toBe("y");
	expect(frame?.timestamp).toEqual(Timestamp.unscaled(other.start));
});

test("unknown track metadata keeps presentation-time expiry until accepted", () => {
	manualTime(10_000);
	const producer = hooks.pendingTrack("pending");
	try {
		// Joined before the first group, so each places at group 0.
		const before = hooks.serves(producer.subscribe(latest(Duration.millis(500))));
		const after = hooks.serves(producer.subscribe(latest(Duration.millis(500))));
		// Appended at the next keys: a timed start has no key before the track's timescale is known.
		for (let second = 0; second < 4; second++) appendAt(producer, second * 1000);
		// No wall time passes. Until metadata is accepted, buffered timestamps still
		// prove that the two oldest groups are outside this reader's media budget.
		expect(drain(before)).toEqual([3n, 2n]);
		producer.accept({ timescale: Timescale.MILLI, maxAge: null });
		expect(drain(after)).toEqual([3n, 2n]);
	} finally {
		producer.finish();
		producer.close();
	}
});

// The wall clock judges an untimed track, so a new subscriber starts at the oldest cached
// group it doesn't find stale, the way a timed one does: a group is stale once its
// successor arrived a full budget ago.
test("an untimed subscriber starts at the oldest fresh group", () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("test", { maxAge: null });
	try {
		// Group N's successor arrives N + 1 seconds in.
		for (let i = 0; i < 5; i++) {
			producer.writeFrame({ payload: enc.encode(`${i}`), timestamp: Timestamp.unscaled(i) });
			clock.set(10_000 + (i + 1) * 1000);
		}

		// Four seconds after group 4 arrived, groups 0 to 2 were superseded 4, 3, and 2
		// seconds ago: past a 1.5s budget. Group 3 was superseded 1s ago.
		expect(drain(producer.subscribe(withMax({ delay: { max: Duration.millis(1500) } })))).toEqual([4n, 3n]);
		// No budget takes the newest group alone, which is never stale.
		const live = producer.subscribe();
		expect(drain(live)).toEqual([4n]);
		expect(drain(producer.subscribe(withMax({ delay: { max: Duration.millis(60_000) } })))).toEqual([
			4n,
			3n,
			2n,
			1n,
			0n,
		]);

		producer.writeFrame({ payload: enc.encode("5"), timestamp: Timestamp.unscaled(5n) });
		expect(drain(live)).toEqual([5n]);
	} finally {
		producer.finish();
		producer.close();
	}
});

test("an untimed subscriber keeps to the newest group under its end", () => {
	const producer = untimedTrack(5);
	// A local cap hides the groups past it, so the newest one under it is still fresh.
	const subscriber = producer.subscribe(superseding());
	subscriber.withRange({ end: { excluded: 3n } });
	expect(drain(subscriber)).toEqual([2n]);
	// A range's own end hides nothing: group 3 superseded group 2.
	expect(drain(producer.subscribe(superseding(2n)))).toEqual([]);
	// The latest group is past the end.
	expect(drain(producer.subscribe({ ranges: [{ ...LATEST_RANGE, end: 2n }] }))).toEqual([]);
});

test("an empty group's declared span bounds its neighbors", () => {
	const track = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	hooks.createEmpty(track, 10n).finishAt(30n);
	const append = (ms: number) => track.appendGroup({ timestamp: Timestamp.fromMillis(ms), payload: enc.encode("x") });
	expect(() => append(20)).toThrow(TimestampMismatch);
	append(30).finish();
	track.finish();
	track.close();
});

// TEMPORARY MIGRATION, delete in 0.23: only a received copy's group may share the next start with its
// last frame, whichever lands first. Mirrors the Rust `only_a_received_group_shares_the_next_start`.
test("only a received group's frame shares the next group's start", () => {
	const at = (ms: number) => ({ timestamp: Timestamp.fromMillis(ms), payload: enc.encode("x") });
	for (const received of [true, false]) {
		const make = () => {
			const track = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
			if (received) hooks.receiveTrack(track);
			const open = (ms: number) => {
				const group = received
					? hooks.receiveGroup(track, { start: BigInt(ms), offset: 0 })
					: hooks.createEmpty(track, BigInt(ms));
				group.writeFrame(at(ms));
				return group;
			};
			return { track, open };
		};
		const check = (write: () => unknown) =>
			received ? expect(write).not.toThrow() : expect(write).toThrow(TimestampMismatch);

		const inOrder = make();
		inOrder.open(10).writeFrame(at(20));
		check(() => inOrder.open(20));

		const overtaken = make();
		const lower = overtaken.open(10);
		overtaken.open(20);
		check(() => lower.writeFrame(at(20)));
		expect(() => lower.writeFrame(at(21))).toThrow(TimestampMismatch);
		expect(() => lower.finishAt(21n)).toThrow(TimestampMismatch);

		// Never a start inside a span, nor below a frame.
		const inside = make();
		inside.open(10).writeFrame(at(30));
		expect(() => inside.open(20)).toThrow(TimestampMismatch);
		const declared = make();
		declared.open(10).finishAt(30n);
		expect(() => declared.open(20)).toThrow();
		for (const { track } of [inOrder, overtaken, inside, declared]) track.close();
	}
});

test("a refused single-frame write leaves no group", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const subscriber = producer.subscribe(withMax({ order: "ascending", delay: { max: Duration.millis(60_000) } }));
	// A mismatched timestamp is refused before any group exists.
	expect(() => producer.writeFrame({ payload: enc.encode("x"), timestamp: Timestamp.unscaled(0n) })).toThrow(
		TimestampMismatch,
	);
	expect(producer.largest()).toBeUndefined();
	// Group 0, presenting at 10 ms.
	appendAt(producer, 10, "y");
	// A start past group 0's key but inside its span is refused before that group exists too.
	expect(() => producer.writeFrame({ payload: enc.encode("z"), timestamp: Timestamp.fromMillis(5) })).toThrow(
		TimestampMismatch,
	);
	expect(producer.largest()).toEqual({ group: 0n, frame: 0 });
	expect(subscriber.tryRecvGroup()?.start).toBe(0n);
	expect(subscriber.tryRecvGroup()).toBeUndefined();
	// Past the span, the write lands at its start.
	producer.writeFrame({ payload: enc.encode("w"), timestamp: Timestamp.fromMillis(11) });
	expect(subscriber.tryRecvGroup()?.start).toBe(11n);
});

test("a scale-less single-frame write lands at its key", () => {
	const producer = new TrackProducer("test", { maxAge: null });
	const subscriber = producer.subscribe(withMax({ delay: { max: Duration.millis(60_000) } }));
	producer.writeFrame({ payload: enc.encode("a"), timestamp: Timestamp.unscaled(3n) });
	// A key at or below one held is a rewind, refused before any group exists.
	expect(() => producer.writeFrame({ payload: enc.encode("b"), timestamp: Timestamp.unscaled(3n) })).toThrow(
		TimestampMismatch,
	);
	expect(() => producer.writeFrame({ payload: enc.encode("b"), timestamp: Timestamp.unscaled(1n) })).toThrow(
		TimestampMismatch,
	);
	producer.writeFrame({ payload: enc.encode("c"), timestamp: Timestamp.unscaled(5n) });
	expect(drain(subscriber)).toEqual([5n, 3n]);
	// The keys below each write are skipped, so creating one is refused.
	expect(() => hooks.createEmpty(producer, 4n)).toThrow(Skipped);
});

test.each([StreamCode.Cancel, StreamCode.DeliveryTimeout])(
	"recvGroup withholds a live group aborted before the read (%p)",
	async (code) => {
		const producer = new TrackProducer("video", { maxAge: null });
		const reader = producer.subscribe({ ranges: [{ start: 0n, order: "ascending" }] });
		const held = reader.fork();
		const group = hooks.createEmpty(producer, 0n);
		group.writeFrame(textFrame("prefix", Timestamp.unscaled(0n)));
		const taken = await held.recvGroup();
		if (code === StreamCode.Cancel) group.abort();
		else hooks.abortGroup(group, new StreamError(code));
		const next = reader.recvGroup();
		hooks.createEmpty(producer, 1n).finish();
		expect((await next)?.start).toBe(1n);
		expect(await taken?.readFrame().then(frameText)).toBe("prefix");
		await expect(taken?.readFrame()).rejects.toMatchObject({ code });
		reader.close();
		held.close();
		producer.close();
	},
);

test("an explicit drop survives outside the group cache, an aborted group records none", async () => {
	const producer = new TrackProducer("video", {});
	const reader = producer.subscribe({ ranges: [{}] });
	hooks.dropTrackGroups(producer, 3n, 4n, { reason: "drop" });
	expect(hooks.tryRecvGroup(reader, true)).toEqual({ kind: "drop", start: 3n, end: 4n, reason: "drop" });

	const group = hooks.createEmpty(producer, 4n);
	group.abort();
	await settle();
	// The reader reports its own miss for group 4. Only group 3 has a track verdict.
	expect(hooks.tryRecvGroup(reader, true)).toEqual({
		kind: "drop",
		start: 4n,
		end: 5n,
		reason: "drop",
	});
	expect(hooks.holeEnd(reader, 4n, true)).toBeUndefined();

	reader.close();
	producer.finish();
	producer.close();
});

test("a group ended by a cancel or cache policy is a hole, not a drop", async () => {
	const producer = new TrackProducer("video", {});
	const reader = producer.subscribe(withMax({ delay: { max: Duration.millis(60_000) } }));
	const holes = [
		new StreamError(StreamCode.Cancel, { message: "cancel" }),
		new StreamError(StreamCode.Old, { message: "old" }),
		new StreamError(StreamCode.Evicted, { message: "evicted" }),
		new StreamError(StreamCode.DeliveryTimeout, { message: "late" }),
		new TooFarBehind(),
	];
	for (const [key, hole] of holes.entries()) {
		const group = hooks.createEmpty(producer, BigInt(key));
		hooks.abortGroup(group, hole);
	}
	await settle();
	for (const key of holes.keys()) expect(hooks.givenUp(reader, BigInt(key)).error).toBeUndefined();

	reader.close();
	producer.finish();
	producer.close();
});

test("a drop ends a group still arriving as not found", async () => {
	const producer = new TrackProducer("video", { maxAge: null });
	const reader = producer.subscribe(withMax({ order: "ascending", delay: { max: Duration.millis(60_000) } }));
	const arriving = hooks.createEmpty(producer, 3n);
	arriving.writeFrame({ payload: enc.encode("3"), timestamp: Timestamp.unscaled(arriving.start) });
	const finished = hooks.createEmpty(producer, 4n);
	finished.writeFrame({ payload: enc.encode("4"), timestamp: Timestamp.unscaled(finished.start) });
	finished.finish();

	const group = await reader.recvGroup();
	expect(group?.start).toBe(3n);
	expect(await group?.readFrame().then(frameText)).toBe("3");
	hooks.dropTrackGroups(producer, 3n, 5n, { reason: "drop" });
	// Settled by the drop itself, not a later reset; the finished group stays whole.
	await expect(group?.readFrame().then(frameText)).rejects.toBeInstanceOf(NotFound);
	const whole = await reader.recvGroup();
	expect(whole?.start).toBe(4n);
	expect(await whole?.readFrame().then(frameText)).toBe("4");

	reader.close();
	producer.finish();
	producer.close();
});

// Write a frame past a group's 32 MiB tail limit, shedding every frame before it.
function overflowTail(group: GroupProducer): void {
	group.writeFrame({ payload: new Uint8Array(32 * 1024 * 1024 + 1), timestamp: Timestamp.unscaled(group.start) });
}

// A reader on a received copy that fails waits out a duplicate still held for its group, then
// continues on it from its frame with nothing repeated or missed. A released hold leaves the
// failure, even to a reader only watching `closed`, as does a duplicate starting past the reader's
// frame. One that sheds the reader's frame after taking over evicts it, as any copy does a reader
// behind it. A re-offer that fails too hands over to the next. A reader closed while it waits ends
// cleanly and can be closed again, and one closed with frames still buffered reads them first.
test.each([
	"reoffer",
	"readable",
	"released",
	"observed",
	"shedObserved",
	"unserved",
	"twice",
	"leaving",
	"closed",
	"past",
	"shed",
])("a failed copy continues on its held re-offer (%p)", async (kind) => {
	const producer = new TrackProducer("video", { maxAge: null });
	hooks.receiveTrack(producer);
	const first = hooks.receiveGroup(producer, { start: 3n, offset: 0 });
	first.writeFrame({ payload: enc.encode("a"), timestamp: Timestamp.unscaled(first.start) });
	const reader = first.consume();
	expect(await reader.readFrame().then(frameText)).toBe("a");

	const arriving = hooks.arrivingGroup(producer, 3n);
	expect(arriving).toBeDefined();
	const failed = new Error("reset");
	if (kind === "closed") {
		// A frame still buffered when the copy fails stays readable after a close.
		first.writeFrame({ payload: enc.encode("c"), timestamp: Timestamp.unscaled(first.start) });
		hooks.abortGroup(first, failed);
		reader.close();
		expect(await reader.readFrame().then(frameText)).toBe("c");
		expect(await reader.readFrame().then(frameText)).toBeUndefined();
		arriving?.release();
		producer.close();
		return;
	}
	hooks.abortGroup(first, failed);
	if (kind === "observed") {
		let closed: Error | null | undefined;
		void reader.closed.then((value) => {
			closed = value;
		});
		await settle();
		expect(closed).toBeUndefined();
		arriving?.release();
		await settle();
		expect(closed).toBe(failed);
		// The failure it reported stands: a re-offer arriving later does not take over.
		const late = hooks.receiveGroup(producer, { start: 3n, offset: 0 });
		late.writeFrame({ payload: enc.encode("a"), timestamp: Timestamp.unscaled(late.start) });
		late.writeFrame({ payload: enc.encode("b"), timestamp: Timestamp.unscaled(late.start) });
		await expect(reader.readFrame().then(frameText)).rejects.toBe(failed);
		producer.close();
		return;
	}
	if (kind === "twice") {
		// The reader reaches neither re-offer before the third copy takes over.
		const second = hooks.receiveGroup(producer, { start: 3n, offset: 0 });
		arriving?.release();
		const held = hooks.arrivingGroup(producer, 3n);
		hooks.abortGroup(second, failed);
		await settle();
		expect(reader.closed.peek()).toBeUndefined();
		const third = hooks.receiveGroup(producer, { start: 3n, offset: 0 });
		held?.release();
		third.writeFrame({ payload: enc.encode("a"), timestamp: Timestamp.unscaled(third.start) });
		third.writeFrame({ payload: enc.encode("b"), timestamp: Timestamp.unscaled(third.start) });
		third.finish();
		expect(await reader.readFrame().then(frameText)).toBe("b");
		expect(await reader.readFrame().then(frameText)).toBeUndefined();
		expect(await reader.closed).toBeNull();
		producer.close();
		return;
	}
	if (kind === "shedObserved") {
		// A re-offer that took over and then shed the reader's frame settles `closed` then.
		const again = hooks.receiveGroup(producer, { start: 3n, offset: 0 });
		arriving?.release();
		for (const payload of ["a", "b", "c"])
			again.writeFrame({ payload: enc.encode(payload), timestamp: Timestamp.unscaled(again.start) });
		let closed: Error | null | undefined;
		void reader.closed.then((value) => {
			closed = value;
		});
		await settle();
		expect(closed).toBeUndefined();
		overflowTail(again);
		await settle();
		expect(closed).toMatchObject({ code: StreamCode.Evicted });
		producer.close();
		return;
	}
	if (kind === "unserved") {
		// A re-offer starting past the reader's frame cannot take over, so `closed` settles once
		// nothing else is held.
		hooks.receiveGroup(producer, { start: 3n, offset: 2 });
		arriving?.release();
		await settle();
		expect(reader.closed.peek()).toBe(failed);
		producer.close();
		return;
	}
	let read: string | Uint8Array | undefined | Error;
	// A readiness poll waits the same way, and adopts the re-offer rather than spinning on the
	// failed copy.
	const pending =
		kind === "readable"
			? reader.readable().then(() => reader.tryReadFrame()?.payload)
			: reader.readFrame().then(frameText);
	const reading = pending.then(
		(frame) => {
			read = frame;
		},
		(err: Error) => {
			read = err;
		},
	);
	await settle();
	expect(read).toBeUndefined();
	expect(reader.closed.peek()).toBeUndefined();

	if (kind === "leaving") {
		reader.close();
		await reading;
		expect(read).toBeUndefined();
		// Closing is idempotent, even after the wait was cancelled.
		reader.close();
		arriving?.release();
		producer.close();
		return;
	}
	if (kind === "released") {
		arriving?.release();
		await reading;
		expect(read).toBe(failed);
		expect(await reader.closed).toBe(failed);
		producer.close();
		return;
	}
	const again = hooks.receiveGroup(producer, { start: 3n, offset: kind === "past" ? 2 : 0 });
	arriving?.release();
	if (kind === "shed") {
		// The re-offer drops frames 0 and 1 to its tail limit before the reader reaches it.
		again.writeFrame({ payload: enc.encode("a"), timestamp: Timestamp.unscaled(again.start) });
		again.writeFrame({ payload: enc.encode("b"), timestamp: Timestamp.unscaled(again.start) });
		overflowTail(again);
		await reading;
		expect(read).toMatchObject({ code: StreamCode.Evicted });
		producer.close();
		return;
	}
	if (kind === "past") {
		await reading;
		expect(read).toBe(failed);
		producer.close();
		return;
	}
	await settle();
	expect(read).toBeUndefined();
	again.writeFrame({ payload: enc.encode("a"), timestamp: Timestamp.unscaled(again.start) });
	again.writeFrame({ payload: enc.encode("b"), timestamp: Timestamp.unscaled(again.start) });
	again.finish();
	await reading;
	expect(read).toEqual(kind === "readable" ? enc.encode("b") : "b");
	expect(await reader.readFrame().then(frameText)).toBeUndefined();
	expect(await reader.closed).toBeNull();
	producer.close();
});

// A stalled reader continued across a chain of takeovers, each copy writing one frame, keeps no more
// than the tail: its unread frames count against each successor's, so it ends evicted past it.
test("a chain of takeovers keeps a stalled reader within the tail", async () => {
	const producer = new TrackProducer("video", { maxAge: null });
	hooks.receiveTrack(producer);
	const failed = new Error("reset");
	const payload = new Uint8Array(9 * 1024 * 1024);
	let copy = hooks.receiveGroup(producer, { start: 3n, offset: 0 });
	const reader = copy.consume();
	for (let index = 0; index < 8; index++) {
		copy.writeFrame({ payload, timestamp: Timestamp.unscaled(copy.start) });
		const held = hooks.arrivingGroup(producer, 3n);
		hooks.abortGroup(copy, failed);
		copy = hooks.receiveGroup(producer, { start: 3n, offset: index + 1 });
		held?.release();
	}
	copy.finish();
	expect(await reader.closed).toMatchObject({ code: StreamCode.Evicted });
	producer.close();
});

// While a duplicate is held, a failed copy keeps each mirror open and the copy that takes over tees
// into it from the frame it reached: a sink still buffering the group hands it out once, a frame cut
// short is read whole from the successor unless a reader already took part of it, readers at
// different frames each continue from their own, and with no takeover every mirror fails once.
test.each(["buffered", "handed", "partial", "replay", "positions", "once"])(
	"a held copy's mirrors continue on its successor (%p)",
	async (kind) => {
		const producer = new TrackProducer("video", { maxAge: null });
		hooks.receiveTrack(producer);
		const track = producer.subscribe();
		const first = hooks.receiveGroup(producer, { start: 3n, offset: 0 });
		first.writeFrame({ payload: enc.encode("a"), timestamp: Timestamp.unscaled(first.start) });
		const arriving = hooks.arrivingGroup(producer, 3n);
		const failed = new Error("reset");
		const takeover = () => {
			const again = hooks.receiveGroup(producer, { start: 3n, offset: 0 });
			arriving?.release();
			for (const payload of ["a", "b", "c"])
				again.writeFrame({ payload: enc.encode(payload), timestamp: Timestamp.unscaled(again.start) });
			again.finish();
		};

		if (kind === "buffered" || kind === "handed") {
			// The sink hands the group out before or after its copy fails.
			const handed = kind === "handed" ? await track.recvGroup() : undefined;
			if (handed) expect(await handed.readFrame().then(frameText)).toBe("a");
			hooks.abortGroup(first, failed);
			takeover();
			const group = handed ?? (await track.recvGroup());
			expect(group?.start).toBe(3n);
			for (const payload of handed ? ["b", "c"] : ["a", "b", "c"])
				expect(await group?.readFrame().then(frameText)).toBe(payload);
			expect(await group?.readFrame().then(frameText)).toBeUndefined();
			// The sink held one copy of the group, so it hands out nothing more.
			expect(await settled(track.recvGroup())).toBe(false);
		} else if (kind === "partial") {
			const ahead = first.consume();
			const behind = first.consume();
			expect(await ahead.readFrame().then(frameText)).toBe("a");
			const cut = first.createFrame({ size: 2, timestamp: Timestamp.unscaled(first.start) });
			cut.write(enc.encode("b"));
			// `ahead` joins the frame as it arrives; `behind` has yet to reach it.
			const joining = ahead.readFrame().then(frameText);
			await settle();
			hooks.abortGroup(first, failed);
			await expect(joining).rejects.toBe(failed);
			takeover();
			for (const payload of ["a", "b", "c"]) expect(await behind.readFrame().then(frameText)).toBe(payload);
			expect(await behind.readFrame().then(frameText)).toBeUndefined();
		} else if (kind === "replay") {
			// The successor fails partway through a frame the reader already has: no loss to it, so a
			// third copy held for the group still continues it.
			const reader = first.consume();
			expect(await reader.readFrame().then(frameText)).toBe("a");
			hooks.abortGroup(first, failed);
			const second = hooks.receiveGroup(producer, { start: 3n, offset: 0 });
			arriving?.release();
			const held = hooks.arrivingGroup(producer, 3n);
			second.createFrame({ size: 2, timestamp: Timestamp.unscaled(second.start) }).write(enc.encode("a"));
			hooks.abortGroup(second, failed);
			await settle();
			expect(reader.closed.peek()).toBeUndefined();
			const third = hooks.receiveGroup(producer, { start: 3n, offset: 0 });
			held?.release();
			for (const payload of ["a", "b"])
				third.writeFrame({ payload: enc.encode(payload), timestamp: Timestamp.unscaled(third.start) });
			third.finish();
			expect(await reader.readFrame().then(frameText)).toBe("b");
			expect(await reader.readFrame().then(frameText)).toBeUndefined();
		} else if (kind === "positions") {
			first.writeFrame({ payload: enc.encode("b"), timestamp: Timestamp.unscaled(first.start) });
			const readers = [first.consume(), first.consume(), first.consume()];
			expect(await readers[1].readFrame().then(frameText)).toBe("a");
			expect(await readers[2].readFrame().then(frameText)).toBe("a");
			expect(await readers[2].readFrame().then(frameText)).toBe("b");
			hooks.abortGroup(first, failed);
			takeover();
			const rest = [["a", "b", "c"], ["b", "c"], ["c"]];
			for (const [i, reader] of readers.entries()) {
				for (const payload of rest[i]) expect(await reader.readFrame().then(frameText)).toBe(payload);
				expect(await reader.readFrame().then(frameText)).toBeUndefined();
				expect(await reader.closed).toBeNull();
			}
		} else {
			const group = await track.recvGroup();
			const reader = first.consume();
			first.writeFrame({ payload: enc.encode("b"), timestamp: Timestamp.unscaled(first.start) });
			hooks.abortGroup(first, failed);
			await settle();
			expect(group?.closed.peek()).toBeUndefined();
			expect(reader.closed.peek()).toBeUndefined();
			arriving?.release();
			// A released hold ends each mirror with the copy's failure, once, after what it buffered.
			arriving?.release();
			for (const mirror of [group, reader]) {
				expect(await mirror?.readFrame().then(frameText)).toBe("a");
				expect(await mirror?.readFrame().then(frameText)).toBe("b");
				await expect(mirror?.readFrame().then(frameText)).rejects.toBe(failed);
				expect(await mirror?.closed).toBe(failed);
			}
			// A re-offer arriving later serves new readers only.
			const late = hooks.receiveGroup(producer, { start: 3n, offset: 0 });
			late.writeFrame({ payload: enc.encode("a"), timestamp: Timestamp.unscaled(late.start) });
			await expect(reader.readFrame().then(frameText)).rejects.toBe(failed);
			expect(await late.consume().readFrame().then(frameText)).toBe("a");
		}
		track.close();
		producer.close();
	},
);

// A subscriber's reader of a failed copy keeps its place when a re-offer replaces that copy in the
// track, continuing on it, and its budget still gives up on it while it waits on a held re-offer.
test.each(["buffered", "expires"])("a subscriber's failed copy waits on its re-offer (%p)", async (kind) => {
	manualTime(0);
	await subscriberReoffer(kind);
});

async function subscriberReoffer(kind: string): Promise<void> {
	const producer = new TrackProducer("video", { timescale: Timescale.MILLI, maxAge: null });
	hooks.receiveTrack(producer);
	const track = producer.subscribe(latest(Duration.millis(500)));
	const first = hooks.receiveGroup(producer, { start: 3n, offset: 0 });
	first.writeFrame({ payload: enc.encode("a"), timestamp: Timestamp.fromMillis(0) });
	first.writeFrame({ payload: enc.encode("b"), timestamp: Timestamp.fromMillis(1) });
	const reader = await track.recvGroup();
	if (!reader) throw new Error("missing group");
	expect(await reader.readFrame().then(frameText)).toBe("a");

	const arriving = hooks.arrivingGroup(producer, 3n);
	const failed = new Error("reset");
	hooks.abortGroup(first, failed);
	if (kind === "expires") {
		expect(await reader.readFrame().then(frameText)).toBe("b");
		let read: unknown;
		reader
			.readFrame()
			.then(frameText)
			.then(
				(frame) => {
					read = frame;
				},
				(err: unknown) => {
					read = err;
				},
			);
		// Group 4 bounds group 3's reach at 1s, and group 5 puts the edge a second past it.
		for (const [key, millis] of [
			[4n, 1000],
			[5n, 2000],
		] as const) {
			hooks
				.receiveGroup(producer, { start: key, offset: 0 })
				.writeFrame({ payload: enc.encode("x"), timestamp: Timestamp.fromMillis(millis) });
		}
		await settle();
		expect(read).toMatchObject({ code: StreamCode.Old });
		arriving?.release();
		producer.close();
		return;
	}
	// The re-offer replaces the failed copy in the track before the reader takes `b`.
	const again = hooks.receiveGroup(producer, { start: 3n, offset: 0 });
	arriving?.release();
	again.writeFrame({ payload: enc.encode("a"), timestamp: Timestamp.fromMillis(0) });
	again.writeFrame({ payload: enc.encode("b"), timestamp: Timestamp.fromMillis(1) });
	again.writeFrame({ payload: enc.encode("c"), timestamp: Timestamp.fromMillis(2) });
	again.finish();
	expect(await reader.readFrame().then(frameText)).toBe("b");
	expect(await reader.readFrame().then(frameText)).toBe("c");
	expect(await reader.readFrame().then(frameText)).toBeUndefined();
	producer.close();
}

// Keep the newest group open so its completion cannot wake a publisher parked after a fill probe.
async function openAfterEviction() {
	const clock = manualTime(0);
	const producer = new TrackProducer("video", { timescale: Timescale.MILLI, maxAge: null });
	for (let i = 0; i < 4; i++) appendFrozen(producer);
	const live = hooks.appendNext(producer);
	live.writeFrame(textFrame("live", Timestamp.fromMillis(4)));
	await clock.advanceTo(CACHE_WINDOW_MS * 2);
	expect(hooks.producerHoldsGroup(producer, 3n)).toBe(false);
	return producer;
}

test("a failed history fill drops only the failed group after the handler closes", async () => {
	const producer = await openAfterEviction();
	const requests = producer.requests();
	const reader = producer.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 0n }] }));
	try {
		expect(drainArrivals(reader)).toEqual([4n]);
		using fill = await requests.requestedFill();
		if (!fill) throw new Error("expected a history fill");
		expect([fill.start, fill.end]).toEqual([0n, 4n]);
		const group = fill.accept(0n);
		if (!group) throw new Error("expected group 0");
		hooks.abortGroup(group, new Error("failed history"));
		requests.close();
		expect(hooks.tryRecvGroup(reader, true)).toEqual({ kind: "drop", start: 0n, end: 1n, reason: "drop" });
		expect(hooks.tryRecvGroup(reader, true)).toEqual({ kind: "idle" });
		const next = fill.accept(1n);
		if (!next) throw new Error("expected the fill to retain group 1");
		next.finish();
	} finally {
		reader.close();
		requests.close();
		producer.close();
	}
});

test("a synchronous history refusal is reported before parking on an open group", async () => {
	const producer = await openAfterEviction();
	const reader = producer.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 0n }] }));
	try {
		// The refusal is judged before the open group folds the read cursor past it, as in Rust.
		expect(hooks.tryRecvGroup(reader, true)).toEqual({ kind: "drop", start: 0n, end: 4n, reason: "drop" });
		const current = hooks.tryRecvGroup(reader, true);
		expect(current.kind).toBe("group");
		if (current.kind === "group") current.group.close();
	} finally {
		reader.close();
		producer.close();
	}
});

test("a history refusal covers only the ranges still being read", async () => {
	const producer = await openAfterEviction();
	const reader = producer.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 0n }] }));
	try {
		drainArrivals(reader);
		expect(hooks.givenUp(reader, 1n).error).toBeDefined();
		const join = { start: { live: { min: null, max: null } } };
		reader.update({ ranges: [{ start: 0n, end: 0n }, join], placed: new Map([[1, 3n]]) });
		expect(hooks.givenUp(reader, 0n).error).toBeDefined();
		expect(hooks.givenUp(reader, 1n).error).toBeUndefined();
		expect(hooks.givenUp(reader, 3n).error).toBeDefined();
		reader.update(withMax({ delay: { max: null }, ranges: [{ start: 4n }] }));
		expect(hooks.givenUp(reader, 0n).error).toBeUndefined();
		expect(hooks.givenUp(reader, 3n).error).toBeUndefined();
	} finally {
		reader.close();
		producer.close();
	}
});

test("a drop below the window is reported once the window lowers to it", () => {
	const producer = new TrackProducer("video", {});
	const reader = producer
		.subscribe(withMax({ delay: { max: Duration.millis(60_000) } }))
		.withRange({ start: { included: 5n } });
	hooks.dropTrackGroups(producer, 2n, 3n, { reason: "drop" });
	expect(hooks.tryRecvGroup(reader, true)).toEqual({ kind: "idle" });

	reader.withRange({ start: { included: 0n } });
	expect(hooks.tryRecvGroup(reader, true)).toEqual({ kind: "drop", start: 2n, end: 3n, reason: "drop" });

	reader.close();
	producer.close();
});

test("a re-created cut group is served, not dropped", async () => {
	const producer = new TrackProducer("video", {});
	const reader = producer.subscribe(withMax({ delay: { max: Duration.millis(60_000) } }));
	const cut = hooks.createEmpty(producer, 4n);
	hooks.abortGroup(cut, new Error("cut"));
	await settle();

	hooks.createEmpty(producer, 4n);
	await settle();
	const recv = hooks.tryRecvGroup(reader, true);
	expect(recv.kind === "group" ? recv.group.start : recv).toBe(4n);

	reader.close();
	producer.finish();
	producer.close();
});

test("a reported drop still allows a late group, handed out once", () => {
	const producer = new TrackProducer("video", {});
	const reader = producer.subscribe(withMax({ delay: { max: Duration.millis(60_000) } }));
	hooks.dropTrackGroups(producer, 2n, 4n, { reason: "drop" });
	expect(hooks.tryRecvGroup(reader, true)).toEqual({ kind: "drop", start: 2n, end: 4n, reason: "drop" });
	expect(hooks.tryRecvGroup(reader, true)).toEqual({ kind: "idle" });
	hooks.createEmpty(producer, 3n).finish();
	const recv = hooks.tryRecvGroup(reader, true);
	expect(recv.kind === "group" ? recv.group.start : recv).toBe(3n);
	if (recv.kind === "group") recv.group.close();
	expect(hooks.tryRecvGroup(reader, true)).toEqual({ kind: "idle" });
	reader.close();
	producer.finish();
	producer.close();
});

test("a received stale drop settles only the readers it covers", () => {
	const producer = new TrackProducer("video", { timescale: Timescale.MILLI, maxAge: null });
	// Held, so each live join reaching back past every group places at it.
	putGroup(producer, 0n, 0);
	// A live join from the oldest group, judged within `max`.
	const reader = (max: number, end?: bigint) =>
		producer.subscribe(
			withMax({
				delay: { max: Duration.millis(max) },
				ranges: [end === undefined ? {} : { end: end - 1n }],
			}),
		);
	const covering = reader(500);
	const narrower = reader(100);
	const wider = reader(5000);
	const bounded = reader(500, 4n);
	const capped = reader(500).withRange({ end: { excluded: 4n } });
	// History above the run, which never goes stale.
	const above = producer.subscribe({ ranges: [{ start: 3n }] });
	const stale = staleHole(500);
	hooks.dropTrackGroups(producer, 1n, 3n, stale);
	const skip = skipHole();
	hooks.dropTrackGroups(producer, 3n, 4n, skip);
	const dropped = (subscriber: typeof covering) => {
		const runs: [bigint, bigint, boolean][] = [];
		for (let run = hooks.tryDrop(subscriber); run; run = hooks.tryDrop(subscriber))
			runs.push([run.start, run.end, run.reason === "skip"]);
		return runs;
	};
	const settled: [bigint, bigint, boolean][] = [
		[1n, 3n, false],
		[3n, 4n, true],
	];
	expect(dropped(covering)).toEqual(settled);
	// A narrower budget is settled too.
	expect(dropped(narrower)).toEqual(settled);
	// A range's end hides nothing.
	expect(dropped(bounded)).toEqual(settled);
	// A wider budget waits, a locally capped reader may judge otherwise, and a range above the run lacks it.
	for (const subscriber of [wider, capped, above]) expect(dropped(subscriber)).toEqual([[3n, 4n, true]]);
	for (const subscriber of [covering, narrower, wider, bounded, capped, above]) subscriber.close();
	producer.close();
});

// The group streams and a stale drop are unordered, so a drop may reach the copy before the groups
// it rests on. A reader capped where the upstream judged sees the same groups above the run, so it
// takes the verdict instead of fetching a group the groups above would still convict. One whose range
// merely ends there is judged against every group, so it needs no match. Mirrors the Rust test.
test("a received stale drop settles a reader capped where the upstream judged it", () => {
	const producer = new TrackProducer("video", { timescale: Timescale.MILLI, maxAge: null });
	putGroup(producer, 0n, 0);
	const reader = (max: number, cap: bigint) =>
		producer.subscribe(withMax({ delay: { max: Duration.millis(max) } })).withRange({ end: { excluded: cap } });
	const bounded = producer.subscribe(withMax({ delay: { max: Duration.millis(500) }, ranges: [{ end: 2n }] }));
	const same = reader(500, 4n);
	const narrower = reader(100, 4n);
	const wider = reader(5000, 4n);
	const lower = reader(500, 3n);
	const higher = reader(500, 5n);
	hooks.dropTrackGroups(producer, 1n, 3n, staleHole(500, 4n));
	const dropped = (subscriber: typeof same) => {
		const runs: [bigint, bigint][] = [];
		for (let run = hooks.tryDrop(subscriber); run; run = hooks.tryDrop(subscriber)) runs.push([run.start, run.end]);
		return runs;
	};
	expect(dropped(same)).toEqual([[1n, 3n]]);
	expect(dropped(narrower)).toEqual([[1n, 3n]]);
	expect(dropped(bounded)).toEqual([[1n, 3n]]);
	// A wider budget still asks, and a cap apart from the verdict's may see other groups above it.
	for (const subscriber of [wider, lower, higher]) expect(dropped(subscriber)).toEqual([]);
	for (const subscriber of [same, narrower, bounded, wider, lower, higher]) subscriber.close();
	producer.close();
});

// A received stale run starting in a hole between a reader's ranges settles the part of it inside a
// later range: that piece is reported, while the keys in the hole are none of the reader's. Mirrors the Rust
// `a_stale_run_from_a_hole_settles_its_part_in_a_later_range`.
test("a stale run from a hole settles its part in a later range", () => {
	const producer = receivedTrack({ timescale: Timescale.MILLI });
	hooks.awaitEdge(producer);
	try {
		putGroup(producer, 20n, 20);
		const join = (end?: bigint): Range => ({
			start: { live: { min: null, max: Duration.millis(500) } },
			...(end === undefined ? {} : { end }),
		});
		// Placed at 0 through 3, and from 10 on.
		const placed = new Map([
			[0, 0n],
			[1, 10n],
		]);
		const reader = producer.subscribe({ ranges: [join(3n), join()], placed });
		hooks.dropTrackGroups(producer, 5n, 12n, staleHole(500));
		const run = hooks.tryDrop(reader);
		expect(run && [run.start, run.end]).toEqual([10n, 12n]);
		expect(hooks.tryDrop(reader)).toBeUndefined();
		reader.close();
	} finally {
		producer.close();
	}
});

// A received stale run over history and a live join settles the part under the join's budget: that part
// is reported and asked of no fill, while the history is still asked. Mirrors the Rust
// `a_stale_run_settles_a_live_join_beside_history`.
test.each([
	["short of the join", 1n, undefined],
	["up to the join", 3n, [2n, 4n]],
] as const)("a stale run settles a live join beside history %s", async (_, end, asked) => {
	const producer = receivedTrack({ timescale: Timescale.MILLI });
	const requests = producer.requests();
	try {
		const reader = producer.subscribe({
			ranges: [{ start: 0n, end }, { start: { live: { min: null, max: Duration.secs(1) } } }],
			placed: new Map([[1, 4n]]),
		});
		for (const key of [0n, 1n, 6n]) putGroup(producer, key, Number(key));
		hooks.dropTrackGroups(producer, 2n, 6n, staleHole(1000));
		expect(drainGroups(reader)).toEqual([6n, 1n, 0n]);
		const run = hooks.tryDrop(reader);
		expect(run && [run.start, run.end]).toEqual([4n, 6n]);
		expect(hooks.tryDrop(reader)).toBeUndefined();
		let fill: [bigint, bigint] | undefined;
		void requests.requestedFill().then((next) => {
			fill = next && [next.start, next.end];
		});
		await Promise.resolve();
		await Promise.resolve();
		expect(fill).toEqual(asked === undefined ? undefined : [...asked]);
		reader.close();
	} finally {
		requests.close();
		producer.close();
	}
});

test("a superseded stale run is unknown again, and its group is handed out", () => {
	const producer = new TrackProducer("video", {});
	const reader = producer.subscribe(withMax({ delay: { max: Duration.millis(500) }, ranges: [{ start: 0n }] }));
	hooks.dropTrackGroups(producer, 1n, 2n, staleHole(500));
	hooks.supersedeStale(producer);
	expect(hooks.tryDrop(reader)).toBeUndefined();
	hooks.createEmpty(producer, 1n).finish();
	const recv = hooks.tryRecvGroup(reader, true);
	expect(recv.kind === "group" ? recv.group.start : recv).toBe(1n);
	if (recv.kind === "group") recv.group.close();
	reader.close();
	producer.finish();
	producer.close();
});

test("superseding withdraws a partly reported stale run", () => {
	const producer = new TrackProducer("video", {});
	const reader = producer.subscribe(withMax({ delay: { max: Duration.millis(500) }, ranges: [{ start: 0n }] }));
	hooks.dropTrackGroups(producer, 4n, 5n, { reason: "drop" });
	expect(hooks.tryDrop(reader)).toMatchObject({ start: 4n, end: 5n });
	hooks.dropTrackGroups(producer, 3n, 7n, staleHole(500));
	// Past the track's max age, so named by what this reader asked of its history: no max age.
	expect(hooks.tryDrop(reader)).toMatchObject({ start: 3n, end: 4n, maxAge: NO_MAX_DELAY });
	hooks.supersedeStale(producer);
	// 5 and 6 are unknown again.
	expect(hooks.tryDrop(reader)).toBeUndefined();
	reader.close();
	producer.finish();
	producer.close();
});

test("a wide drop is held and reported as one run", () => {
	const producer = new TrackProducer("video", {});
	const reader = producer.subscribe(withMax({ delay: { max: Duration.millis(60_000) } }));
	hooks.dropTrackGroups(producer, 2n, 2n ** 40n, { reason: "drop" });
	expect(hooks.tryRecvGroup(reader, true)).toEqual({ kind: "drop", start: 2n, end: 2n ** 40n, reason: "drop" });

	// A wider drop reports only what this cursor has not reported yet, with its own reason.
	hooks.dropTrackGroups(producer, 1n, 2n ** 40n + 2n, { reason: "old" });
	expect(hooks.tryRecvGroup(reader, true)).toEqual({ kind: "drop", start: 1n, end: 2n, reason: "old" });
	expect(hooks.tryRecvGroup(reader, true)).toEqual({
		kind: "drop",
		start: 2n ** 40n,
		end: 2n ** 40n + 2n,
		reason: "old",
	});
	expect(hooks.tryRecvGroup(reader, true)).toEqual({ kind: "idle" });

	reader.close();
	producer.close();
});

for (const expiry of [undefined, DEFAULT_EXPIRY]) {
	test(`received tracks keep separate final and stale windows with expiry ${expiry !== undefined}`, () => {
		manualTime(0);
		const producer = receivedTrack({ maxAge: Duration.millis(200) });
		hooks.poolTrack(producer, new Pool({ expiry }));
		for (let i = 0n; i <= 1024n; i++) {
			hooks.dropTrackGroups(producer, 2n * i, 2n * i + 1n, i % 2n ? skipHole() : { reason: "drop" });
		}
		// Replaying below the window must not displace a higher verdict.
		hooks.dropTrackGroups(producer, 0n, 1n, skipHole());
		for (let i = 0n; i <= BigInt(MAX_RUNS); i++) {
			const start = 3000n + 2n * i;
			hooks.dropTrackGroups(producer, start, start + 1n, staleHole(200));
		}
		const reader = producer.subscribe({ ranges: [{ start: 0n }] });
		expect(hooks.nextSettledDrop(reader, 0n, 3000n)).toMatchObject({ start: 2n, reason: "skip" });
		expect(hooks.nextSettledDrop(reader, 2048n, 3000n)).toMatchObject({ start: 2048n, reason: "drop" });
		expect(hooks.nextSettledDrop(reader, 3000n, 3004n)).toMatchObject({ start: 3002n, reason: "old" });
		reader.close();
		producer.close();
	});
}

test("splitting a received drop at the final limit forgets the lowest piece", () => {
	const producer = receivedTrack();
	hooks.poolTrack(producer, new Pool());
	for (let key = 0n; key < 4096n; key += 4n) hooks.dropTrackGroups(producer, key, key + 3n, { reason: "drop" });
	hooks.dropTrackGroups(producer, 1n, 2n, staleHole(200));
	const reader = producer.subscribe();
	expect(hooks.holeEnd(reader, 0n, true)).toBeUndefined();
	expect(hooks.holeEnd(reader, 2n, true)).toBe(3n);
	reader.close();
	producer.close();
});

test("partial refreshes bound expiry entries even for one received skip", async () => {
	const clock = manualTime(0);
	const producer = receivedTrack();
	hooks.poolTrack(producer, new Pool({ expiry: Duration.millis(400) }));
	hooks.dropTrackGroups(producer, 0n, 1025n, skipHole());
	clock.set(100);
	for (let key = 1n; key < 1025n; key += 2n) hooks.dropTrackGroups(producer, key, key + 1n, skipHole());
	const reader = producer.subscribe();
	expect(hooks.nextSettledDrop(reader, 0n, 1025n)).toMatchObject({ start: 1n, end: 1025n });
	await clock.advanceTo(700);
	expect(hooks.nextSettledDrop(reader, 0n, 1025n)).toBeUndefined();
	reader.close();
	producer.close();
});

test("cached local groups do not extend the publisher skip window", () => {
	const producer = new TrackProducer("test", { maxAge: null });
	hooks.poolTrack(producer, new Pool());
	for (let key = 0n; key <= 2050n; key += 2n) {
		putGroup(producer, key);
		hooks.skipTrackGroups(producer, key + 1n, key + 2n);
	}
	const reader = producer.subscribe();
	// Of 1,026 skips, only the newest 1,024 remain, starting at key 5.
	expect(hooks.holeEnd(reader, 3n, false)).toBeUndefined();
	expect(hooks.holeEnd(reader, 5n, false)).toBe(6n);
	expect(hooks.holeEnd(reader, 2049n, false)).toBe(2050n);
	reader.close();
	producer.close();
});

test("adjacent drops with the same reason merge into one run", () => {
	const producer = new TrackProducer("video", {});
	const reader = producer.subscribe(withMax({ delay: { max: Duration.millis(60_000) } }));
	// Each DROP decodes to its own hole, so runs must merge by value, not identity.
	for (let key = 2n; key < 5n; key++) {
		hooks.dropTrackGroups(producer, key, key + 1n, { reason: "drop" });
	}
	const recv = hooks.tryRecvGroup(reader, true);
	expect(recv.kind === "drop" ? [recv.start, recv.end, recv.reason] : recv).toEqual([2n, 5n, "drop"]);
	expect(hooks.tryRecvGroup(reader, true)).toEqual({ kind: "idle" });

	reader.close();
	producer.close();
});

test("a mid-group end survives eviction and a filtered late reader", async () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("video", {});
	try {
		producer.finishAt({ group: 5n, frame: 5 });
		const group = hooks.createEmpty(producer, 5n);
		for (let i = 0; i < 5; i++)
			group.writeFrame({ payload: new Uint8Array([i]), timestamp: Timestamp.unscaled(group.start) });
		group.finish();
		producer.finish();
		producer.close();
		await clock.advanceTo(10_000 + CACHE_WINDOW_MS + SWEEP_LAG_MS);
		expectEvicted(producer, [5n], [5n]);
		expect(await producer.subscribe().largest()).toEqual({ group: 5n, frame: 4 });
		// The cap excludes the only group, so nothing is within it.
		const reader = producer.subscribe().withRange({ end: { excluded: 5n } });
		expect(await reader.largest()).toBeUndefined();
		expect(hooks.subscriberEnd(reader)).toEqual({ group: 5n, frame: 5 });
		reader.close();
	} finally {
		producer.finish();
		producer.close();
	}
});

test("a wire end repeats or refines but never moves", () => {
	const producer = new TrackProducer("video", {});
	// A FETCH_OK names only the boundary; END_OF_TRACK may then name the frame before it.
	hooks.endTrack(producer, { group: 6n, frame: 0 });
	hooks.endTrack(producer, { group: 5n, frame: 5 });
	hooks.endTrack(producer, { group: 5n, frame: 5 });
	expect(hooks.subscriberEnd(producer.subscribe())).toEqual({ group: 5n, frame: 5 });
	for (const moved of [
		{ group: 5n, frame: 4 },
		{ group: 6n, frame: 0 },
		{ group: 5n, frame: 0 },
	]) {
		expect(() => hooks.endTrack(producer, moved)).toThrow(ProtocolViolation);
	}
	producer.finish();
	producer.close();
});

// An end inside a group that already holds a frame at or past it would leave content the
// end says does not exist.
test("a mid-group end refuses to cut existing frames", () => {
	const producer = new TrackProducer("video", {});
	const group = hooks.createEmpty(producer, 5n);
	for (let i = 0; i < 6; i++)
		group.writeFrame({ payload: new Uint8Array([i]), timestamp: Timestamp.unscaled(group.start) });
	expect(() => producer.finishAt({ group: 5n, frame: 5 })).toThrow(ProtocolViolation);
	expect(hooks.subscriberEnd(producer.subscribe())).toBeUndefined();
	producer.finishAt({ group: 5n, frame: 6 });
	producer.finish();
	producer.close();
});

// A mid-group end caps its group, whether the group exists yet or not.
test.each([true, false])("a mid-group end caps later writes (declared first: %s)", (early) => {
	const producer = new TrackProducer("video", {});
	const end = { group: 5n, frame: 2 };

	if (early) producer.finishAt(end);
	const group = hooks.createEmpty(producer, 5n);
	group.writeFrame({ payload: new Uint8Array([0]), timestamp: Timestamp.unscaled(group.start) });
	if (!early) producer.finishAt(end);
	group.writeFrame({ payload: new Uint8Array([1]), timestamp: Timestamp.unscaled(group.start) });
	expect(() =>
		group.writeFrame({ payload: new Uint8Array([2]), timestamp: Timestamp.unscaled(group.start) }),
	).toThrow("past the track's end");
	expect(group.consume().frameCount).toBe(2);
	expect(() => hooks.createEmpty(producer, 6n)).toThrow();
	producer.finish();
	producer.close();
});

// A closed group `sequence` written into `producer` whose one frame starts at `ms`, aborted
// as ingest does when that frame is refused.
function stampGroup(producer: TrackProducer, key: bigint, ms: number): GroupProducer {
	const group = hooks.createEmpty(producer, key);
	try {
		group.writeFrame({ payload: enc.encode(`${ms}`), timestamp: Timestamp.fromMillis(ms) });
	} catch (err) {
		hooks.abortGroup(group, err as Error);
		throw err;
	}
	group.finish();
	return group;
}

function drainGroups(subscriber: ReturnType<TrackProducer["subscribe"]>): bigint[] {
	const keys: bigint[] = [];
	for (let group = subscriber.tryRecvGroup(); group; group = subscriber.tryRecvGroup()) keys.push(group.start);
	return keys;
}

// An untimed copy whose upstream answers no join, such as a moq-transport one, places a join past
// every group as a time start from 0 while its feed runs: no group it holds ever arrived that long
// ago, and no answer comes to wait for. Mirrors the Rust
// `an_unanswered_copy_places_a_join_past_every_group_at_once`.
test("an unanswered copy places a join past every group at once", () => {
	const producer = receivedTrack();
	const subscriber = producer.subscribe(withMax({ delay: { max: Duration.secs(1) } }));
	putGroup(producer, 0n);
	putGroup(producer, 1n);
	expect(drainGroups(subscriber)).toEqual([1n, 0n]);
});

test("a re-created group is handed out once", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(30_000) });
	const subscriber = producer.subscribe(withMax({ delay: { max: Duration.millis(30_000) } }));
	stampGroup(producer, 0n, 0);
	const aborted = hooks.createEmpty(producer, 1n);
	expect(drainGroups(subscriber)).toEqual([1n, 0n]);

	hooks.abortGroup(aborted, new Error("aborted"));
	stampGroup(producer, 1n, 1);
	stampGroup(producer, 2n, 2);
	expect(drainGroups(subscriber)).toEqual([2n]);
});

// A gap is remembered until a group above it is past the budget, max delay or max age alike.
// Then every group below that one counts as handed out.
test("a gap is forgotten once a group above it is past the budget", () => {
	manualTime(1_000);
	const readers = [
		{ info: { timescale: Timescale.MILLI, maxAge: Duration.millis(30_000) }, maxDelay: Duration.millis(10) },
		{ info: { timescale: Timescale.MILLI, maxAge: Duration.millis(10) }, maxDelay: Duration.millis(3_600_000) },
	];
	for (const { info, maxDelay } of readers) {
		const producer = new TrackProducer("test", info);
		const subscriber = producer.subscribe(withMax({ delay: { max: maxDelay } }));
		// Group 3 never arrives.
		for (const key of [0n, 1n, 2n, 4n, 5n, 6n]) stampGroup(producer, key, Number(key));
		expect(drainGroups(subscriber)).toEqual([6n, 5n, 4n, 2n, 1n, 0n]);
		// Group 4 reaches until group 5 presents at 5ms, so it is past a 10ms budget once the
		// edge presents at 15ms.
		for (let key = 7n; key <= 14n; key++) {
			stampGroup(producer, key, Number(key));
			expect(drainGroups(subscriber)).toEqual([key]);
			expect(hooks.deliveredRuns(subscriber)).toBe(2);
		}
		stampGroup(producer, 15n, 15);
		expect(drainGroups(subscriber)).toEqual([15n]);
		expect(hooks.deliveredRuns(subscriber)).toBe(1);
	}
});

test("an endless track with gaps remembers only those within the budget", () => {
	manualTime(1_000);
	const producer = new TrackProducer("test", {
		timescale: Timescale.MILLI,
		maxAge: Duration.millis(30_000),
	});
	// Groups present 1ms apart, so the budget spans ten of them.
	const subscriber = producer.subscribe(withMax({ delay: { max: Duration.millis(10) } }));
	let most = 0;
	for (let key = 0n; key < 3000n; key++) {
		// Every third group never arrives.
		if (key % 3n === 1n) continue;
		stampGroup(producer, key, Number(key));
		expect(drainGroups(subscriber)).toEqual([key]);
		most = Math.max(most, hooks.deliveredRuns(subscriber));
	}
	expect(most).toBe(5);

	// A late unseen group within the budget is still delivered.
	stampGroup(producer, 2995n, 2995);
	expect(drainGroups(subscriber)).toEqual([2995n]);
});

// A moq-transport frame's time is its Group ID, so it cannot rewind and is checked.
test("IETF provenance survives normalization and keeps the rewind check", () => {
	const extra = { ietf: IetfVersion.DRAFT_22 };
	for (const timescale of [null, Timescale.MILLI]) {
		const info = authoredInfo({ ...extra, timescale });
		expect(info).toMatchObject(extra);
		expect(info.timescale).toBe(timescale);
	}
	const producer = new TrackProducer("rewind", { timescale: Timescale.MILLI, ...extra });
	try {
		stampGroup(producer, 0n, 1000);
		expect(() => stampGroup(producer, 1n, 500)).toThrow(TimestampMismatch);
	} finally {
		producer.finish();
		producer.close();
	}
});

// Mirrors the Rust `an_appended_rewind_is_refused`: starts strictly increase, so an equal start
// is refused like a rewind.
test("an appended rewind is refused, and so is an equal start", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI });
	appendAt(producer, 1000, "a");
	const group = hooks.appendNext(producer);
	expect(() => group.writeFrame({ payload: enc.encode("b"), timestamp: Timestamp.fromMillis(500) })).toThrow(
		TimestampMismatch,
	);
	expect(() => group.writeFrame({ payload: enc.encode("c"), timestamp: Timestamp.fromMillis(1000) })).toThrow(
		TimestampMismatch,
	);
	group.writeFrame({ payload: enc.encode("d"), timestamp: Timestamp.fromMillis(1001) });
});

test("a rewind is refused whichever group lands first", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI });
	stampGroup(producer, 5n, 1000);
	expect(() => stampGroup(producer, 3n, 2000)).toThrow(TimestampMismatch);
	stampGroup(producer, 3n, 500);
	expect(() => stampGroup(producer, 4n, 400)).toThrow(TimestampMismatch);
	expect(() => stampGroup(producer, 4n, 1100)).toThrow(TimestampMismatch);
	stampGroup(producer, 4n, 700);
});

// Subscribers may have seen an aborted group's start, so a replacement at its sequence leaves
// that start as the watermark, and no later group can start before it.
test("a replaced aborted group still bounds later ones", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI });
	const first = hooks.createEmpty(producer, 0n);
	first.writeFrame({ payload: enc.encode("1000"), timestamp: Timestamp.fromMillis(1000) });
	hooks.abortGroup(first, new Error("aborted"));

	const replacement = hooks.createEmpty(producer, 0n);
	replacement.writeFrame({ payload: enc.encode("500"), timestamp: Timestamp.fromMillis(500) });
	replacement.finish();
	expect(() => stampGroup(producer, 1n, 600)).toThrow(TimestampMismatch);
	// Past the watermark, not at it: starts strictly increase.
	stampGroup(producer, 1n, 1500);
});

test("a rewind across large timescales is refused", () => {
	const m = Number.MAX_SAFE_INTEGER;
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI });
	producer.writeFrame({ payload: enc.encode("a"), timestamp: new Timestamp(m - 1, Timescale(m)) });
	// (m - 2) / (m - 1) is earlier than (m - 1) / m, though both cross-products round alike.
	expect(() =>
		producer.writeFrame({ payload: enc.encode("b"), timestamp: new Timestamp(m - 2, Timescale(m - 1)) }),
	).toThrow(TimestampMismatch);
	// Exact for fractions too: 0.75s is later than 0.5s.
	const fractions = new TrackProducer("test", { timescale: Timescale.MILLI });
	fractions.writeFrame({ payload: enc.encode("a"), timestamp: new Timestamp(0.5, Timescale.SECOND) });
	fractions.writeFrame({ payload: enc.encode("b"), timestamp: new Timestamp(750.5, Timescale.MILLI) });
	expect(() =>
		fractions.writeFrame({ payload: enc.encode("c"), timestamp: new Timestamp(1.5, Timescale(4)) }),
	).toThrow(TimestampMismatch);
});

test("a group's first frame is checked against the group below it", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI });
	stampGroup(producer, 1n, 6000);
	const group = hooks.createEmpty(producer, 2n);
	expect(() => group.writeFrame({ payload: enc.encode("early"), timestamp: Timestamp.fromMillis(5000) })).toThrow(
		TimestampMismatch,
	);
});

// A start refused against its neighbors is refused before the track records anything: no group,
// no skip below it, no new largest. Mirrors the Rust `a_refused_start_leaves_the_track_as_it_was`.
test("a refused start leaves the track as it was", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const requests = producer.requests();
	const reader = producer.subscribe(withMax({ order: "ascending", delay: { max: null } }));
	producer.appendGroup(textFrame("x", Timestamp.fromMillis(10))).finish();
	// Created ahead of the appends, running to 40 ms: its span is [30, 41).
	const ahead = requests.createGroup(textFrame("x", Timestamp.fromMillis(30)));
	ahead.writeFrame(textFrame("x", Timestamp.fromMillis(40)));
	expect(drainGroups(reader)).toEqual([10n, 30n]);
	const largest = producer.largest();

	expect(() => producer.appendGroup(textFrame("x", Timestamp.fromMillis(35)))).toThrow(TimestampMismatch);
	expect(() => producer.appendFrame({ size: 1, timestamp: Timestamp.fromMillis(35) })).toThrow(TimestampMismatch);
	expect(() => requests.createGroup(textFrame("x", Timestamp.fromMillis(35)))).toThrow(TimestampMismatch);
	expect(() => requests.createFrame({ size: 1, timestamp: Timestamp.fromMillis(35) })).toThrow(TimestampMismatch);
	expect(producer.largest()).toEqual(largest);
	expect(drainGroups(reader)).toEqual([]);
	// Nothing below 35 was skipped, and an append past the span lands.
	requests.createGroup(textFrame("x", Timestamp.fromMillis(20))).finish();
	producer.appendGroup(textFrame("x", Timestamp.fromMillis(41))).finish();
	expect(drainGroups(reader)).toEqual([20n, 41n]);
});

// A frame of a lower group at or past a higher group's start, and an end past it, are refused on
// every write path: spans never overlap, whichever group lands first. Mirrors the Rust
// `a_lower_group_stays_below_a_higher_start`.
test("a lower group stays below a higher start", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const requests = producer.requests();
	requests.createGroup(textFrame("x", Timestamp.fromMillis(30))).finish();
	const lower = requests.createGroup(textFrame("x", Timestamp.fromMillis(20)));
	expect(() => lower.writeFrame(textFrame("x", Timestamp.fromMillis(30)))).toThrow(TimestampMismatch);
	expect(() => lower.createFrame({ size: 1, timestamp: Timestamp.fromMillis(30) })).toThrow(TimestampMismatch);
	lower.writeFrame(textFrame("x", Timestamp.fromMillis(29)));
	expect(() => lower.finishAt(31n)).toThrow(TimestampMismatch);
	expect(lower.finishAt(30n).consume().end).toBe(30n);
	// Its end is adjacent to the start above, so a group below it ends at most where it starts.
	const below = requests.createGroup(textFrame("x", Timestamp.fromMillis(10)));
	expect(() => below.finishAt(21n)).toThrow(TimestampMismatch);
	below.finishAt(20n);
});

// A scale-less track's groups hold spans of keys, which never overlap either: an end past the next
// group's key is refused, and no group starts inside a lower group's end.
test("a scale-less group's span stays below the next key", () => {
	const producer = new TrackProducer("test", { maxAge: null });
	const unscaled = (key: bigint) => ({ payload: enc.encode(`${key}`), timestamp: Timestamp.unscaled(key) });
	hooks.createGroup(producer, unscaled(5n)).finish();
	const lower = hooks.createGroup(producer, unscaled(2n));
	expect(() => lower.finishAt(6n)).toThrow(TimestampMismatch);
	lower.finishAt(4n);
	expect(() => hooks.createGroup(producer, unscaled(3n))).toThrow(TimestampMismatch);
	hooks.createGroup(producer, unscaled(4n)).finish();
});

test("an evicted group still bounds, and a late group below it is unverified", async () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("test", {
		timescale: Timescale.MILLI,
		maxAge: Duration.millis(60_000),
	});
	for (const [key, ms] of [
		[0n, 1000],
		[1n, 2000],
		[2n, 3000],
	] as const) {
		stampGroup(producer, key, ms);
	}

	// Join before the later eviction, so the post-join watermark still bounds the late group.
	const track = producer.subscribe(withMax({ delay: { max: Duration.millis(60_000) } }));
	// Idle past the cache window, so the next write evicts every group but the new edge.
	clock.set(10_000 + CACHE_WINDOW_MS + 200);
	const edge = hooks.appendNext(producer);
	expect(() => edge.writeFrame({ payload: enc.encode("rewind"), timestamp: Timestamp.fromMillis(2500) })).toThrow(
		TimestampMismatch,
	);
	// Past the evicted group 2's start, not at it: starts strictly increase.
	edge.writeFrame({ payload: enc.encode("edge"), timestamp: Timestamp.fromMillis(3500) });

	// At or below the watermark the lower neighbor may be gone, so the watermark only caps
	// the group and it is accepted without being trusted to time anything.
	expect(() => stampGroup(producer, 1n, 4000)).toThrow(TimestampMismatch);
	stampGroup(producer, 1n, 500).finish();
	edge.finish();
	producer.finish();
	producer.close();

	const timestamps = new Map<bigint, Timestamp | undefined>();
	for (let group = await track.recvGroup(); group; group = await track.recvGroup()) {
		timestamps.set(group.start, hooks.groupTimestamp(group));
	}
	expect(timestamps.get(3n)?.value).toBe(3500);
	expect(timestamps.has(1n)).toBe(true);
	expect(timestamps.get(1n)).toBeUndefined();
});

// The watermark bounds the groups above it by how far the evicted group reached, which a copy of it
// written again raises as it writes. Mirrors the Rust `Spans::frame`.
test("a copy of an evicted group raises the watermark as it writes", () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("test", {
		timescale: Timescale.MILLI,
		maxAge: Duration.millis(60_000),
	});
	try {
		stampGroup(producer, 0n, 1000);
		// Idle past the cache window, so the next write evicts group 0.
		clock.set(10_000 + CACHE_WINDOW_MS + 200);
		stampGroup(producer, 10n, 5000);
		expectEvicted(producer, [0n, 10n], [0n]);
		const again = hooks.createEmpty(producer, 0n);
		again.writeFrame(textFrame("x", Timestamp.fromMillis(1000)));
		again.writeFrame(textFrame("x", Timestamp.fromMillis(4000)));
		again.finish();
		expect(() => stampGroup(producer, 5n, 2000)).toThrow(TimestampMismatch);
		stampGroup(producer, 5n, 4001);
	} finally {
		producer.finish();
		producer.close();
		clock.installed.close();
	}
});

test.each(["descending", "ascending"] as const)(
	"replay and backlogs deliver sparse out-of-order arrivals in %s order without sorting",
	(order) => {
		const producer = new TrackProducer("test", { maxAge: null });
		const all = withMax({ ranges: [{ start: 0n }], delay: { max: null }, order });
		const write = (key: bigint) => {
			const group = hooks.createEmpty(producer, key);
			group.writeFrame({ payload: enc.encode(`${key}`), timestamp: Timestamp.unscaled(group.start) });
			group.finish();
		};
		const drain = (reader: ReturnType<typeof producer.subscribe>) => {
			const seen: bigint[] = [];
			for (let group = reader.tryRecvGroup(); group; group = reader.tryRecvGroup()) {
				const frame = group.tryReadFrame();
				expect(frame && dec.decode(frame.payload)).toBe(`${group.start}`);
				seen.push(group.start);
			}
			return seen;
		};
		const sort = spyOn(Array.prototype, "sort");
		try {
			const live = producer.subscribe(all);
			// Subscribing merges the subscribers' ranges, which sorts them; only arrivals are judged.
			sort.mockClear();
			for (const key of [40n, 10n, 30n, 0n, 20n]) write(key);
			expect(sort).not.toHaveBeenCalled();
			const joined = producer.subscribe(all);
			sort.mockClear();
			// Arrivals below, between and above the joiner's replayed cache.
			for (const key of [25n, 50n, 5n, 35n]) write(key);
			expect(sort).not.toHaveBeenCalled();
			const ascending = [0n, 5n, 10n, 20n, 25n, 30n, 35n, 40n, 50n];
			const expected = order === "ascending" ? ascending : ascending.toReversed();
			expect(drain(live)).toEqual(expected);
			expect(drain(joined)).toEqual(expected);
		} finally {
			sort.mockRestore();
		}
	},
);

// A received track as a wire subscription leaves it: the feed starts at group 0 and its end is
// pending, so lower groups may still arrive behind a higher one. Read from the oldest group unless
// `subscription` says otherwise.
function pendingTail(end: bigint, subscription: Subscription = { ranges: [{}] }) {
	const producer = hooks.pendingTrack("test");
	// A received copy, whose groups arrive in any order.
	hooks.receiveTrack(producer);
	const reader = producer.subscribe(subscription);
	hooks.startTrack(producer, { start: 0n });
	hooks.endTrack(producer, { group: end, frame: 0 });
	const write = (key: bigint) => {
		const group = hooks.createEmpty(producer, key);
		group.finish();
	};
	return { producer, reader, write };
}

/** Whether `read` settled once every pending microtask and timer callback ran. */
async function settled(read: Promise<unknown>): Promise<boolean> {
	let done = false;
	read.then(
		() => (done = true),
		() => (done = true),
	);
	await settle();
	return done;
}

// The end arrives after a higher group did, with lower ones still owed: it must not settle.
test("a received end behind a hole settles only once the hole fills", async () => {
	const producer = new TrackProducer("test", {});
	const reader = producer.subscribe(withMax({ delay: { max: Duration.millis(60_000) } }));
	hooks.receiveTrack(producer);
	hooks.startTrack(producer, { start: 0n });
	const late = hooks.createEmpty(producer, 2n);
	late.finish();
	hooks.endTrack(producer, { group: 3n, frame: 0 });
	await settle();
	expect(producer.closed.peek()).toBeUndefined();

	for (const key of [0n, 1n]) {
		const group = hooks.createEmpty(producer, key);
		group.finish();
	}
	await settle();
	expect(producer.closed.peek()).toBeNull();
	reader.close();
});

test("a pending tail holds readers at a hole until it fills", async () => {
	const { producer, reader, write } = pendingTail(3n);
	write(2n);
	expect((await reader.recvGroup())?.start).toBe(2n);
	let next = reader.recvGroup();
	expect(await settled(next)).toBe(false);

	write(0n);
	expect((await next)?.start).toBe(0n);
	next = reader.recvGroup();
	expect(await settled(next)).toBe(false);

	write(1n);
	expect((await next)?.start).toBe(1n);
	expect(await reader.recvGroup()).toBeUndefined();
	expect(reader.closed.peek()).toBeUndefined();
	producer.finish();
	producer.close();
});

test("a pending tail ends readers at the boundary once the track closes", async () => {
	const { producer, reader, write } = pendingTail(2n);
	write(1n);
	expect((await reader.recvGroup())?.start).toBe(1n);
	const next = reader.recvGroup();
	expect(await settled(next)).toBe(false);

	producer.finish();
	producer.close();
	expect(await next).toBeUndefined();
	expect(await reader.closed).toBeNull();
});

// A FETCH_OK's end of track on a copy no subscription feeds: nothing is in flight below it, so a
// reader above the groups another reader's floor still lacks ends at the boundary.
test("an end no subscription feeds owes no tail", async () => {
	const producer = new TrackProducer("test", {});
	const history = producer.subscribe(
		withMax({
			ranges: [{ start: 0n }],
			delay: { max: Duration.millis(60_000) },
		}),
	);
	const group = hooks.createEmpty(producer, 2n);
	group.finish();
	hooks.endTrack(producer, { group: 3n, frame: 0 });
	const live = producer.subscribe(withMax({ ranges: [{ start: 2n }], delay: { max: Duration.millis(60_000) } }));
	expect((await live.recvGroup())?.start).toBe(2n);
	const next = live.recvGroup();
	expect(await settled(next)).toBe(true);
	expect(await next).toBeUndefined();
	history.close();
	live.close();
	producer.close();
});

// A lite-07 copy holding groups 0 and 2000, with the handler that recovers groups. Mirrors the Rust
// `short`.
function short() {
	const producer = receivedTrack({ timescale: Timescale.MILLI });
	const requests = producer.requests();
	putGroup(producer, 0n, 0);
	putGroup(producer, 2000n, 2000);
	return { producer, requests };
}

// End the subscription feeding `producer` where it is, on a track ending at 8001. Mirrors the Rust
// `seal`.
function seal(producer: TrackProducer) {
	hooks.endTrack(producer, { group: 8001n, frame: 0 });
	hooks.settleTail(producer);
}

// A `short` copy whose subscription ended far short of the track's end, and a live reader on it.
// Mirrors the Rust `sealed_short`.
function sealedShort(max = Duration.ZERO) {
	const { producer, requests } = short();
	seal(producer);
	const reader = producer.subscribe({ ranges: [{ start: { live: { min: null, max } }, order: "ascending" }] });
	return { producer, requests, reader };
}

// Mirrors the Rust `a_sealed_copy_asks_for_its_final_group_before_a_live_join`.
test("a sealed copy asks for its final group before a live join", async () => {
	const { producer, requests, reader } = sealedShort();
	const next = reader.recvGroup();
	expect(await settled(next)).toBe(false);
	expect(hooks.requested(producer).asks()).toEqual([8000n]);
	expect(hooks.peekLargest(reader)).toEqual({ largest: { group: 2000n, frame: 0 }, ended: false });

	// Nothing starts past 2000: the publisher skipped the rest.
	hooks.timeStarts(producer, new Map([[8000n, 2000n]]));
	expect((await next)?.start).toBe(2000n);
	expect(await reader.recvGroup()).toBeUndefined();
	expect(await reader.largest()).toEqual({ group: 2000n, frame: 0 });
	expect(await reader.largest()).toBeUndefined();

	// The copy keeps that answer once nobody asks, so a later join starts at once.
	reader.close();
	hooks.timeStarts(producer, new Map());
	const later = producer.subscribe({
		ranges: [{ ...LATEST_RANGE, order: "ascending" }],
	});
	expect((await later.recvGroup())?.start).toBe(2000n);
	expect(hooks.requested(producer).asks()).toEqual([]);
	requests.close();
});

// Mirrors the Rust `an_open_read_asks_for_a_sealed_copys_final_group_before_it_ends`.
test("an open read asks for a sealed copy's final group before it ends", async () => {
	for (const ordered of [false, true]) {
		const { producer, requests } = short();
		const reader = producer.subscribe({ ranges: [{ order: "ascending" }] });
		const items = ordered ? reader.ordered() : undefined;
		const read = async () => {
			if (!items) return (await reader.recvGroup())?.start;
			const item = await items.nextItem();
			return item?.kind === "group" ? item.group.start : item?.kind;
		};
		expect(await read()).toBe(0n);
		hooks.dropTrackGroups(producer, 1n, 2000n, { reason: "drop" });
		if (ordered) expect(await read()).toBe("gap");
		expect(await read()).toBe(2000n);
		const next = read();
		expect(await settled(next)).toBe(false);
		seal(producer);
		expect(await settled(next)).toBe(false);
		expect(hooks.requested(producer).asks()).toEqual([8000n]);
		hooks.timeStarts(producer, new Map([[8000n, 2000n]]));
		expect(await settled(next)).toBe(true);
		requests.close();
	}
});

// Mirrors the Rust `an_open_read_asks_for_a_sealed_copys_final_group_after_every_group_held`.
test("an open read asks for a sealed copy's final group after every group held", async () => {
	for (const ordered of [false, true]) {
		const { producer, requests } = short();
		seal(producer);
		const reader = producer.subscribe({
			ranges: [{ start: { live: { min: null, max: null } }, order: "ascending" }],
		});
		const items = ordered ? reader.ordered() : undefined;
		const read = async () => {
			if (!items) return (await reader.recvGroup())?.start;
			const item = await items.nextItem();
			return item?.kind === "group" ? item.group.start : item?.kind;
		};
		hooks.dropTrackGroups(producer, 1n, 2000n, { reason: "drop" });
		for (const item of ordered ? ([0n, "gap", 2000n] as const) : [0n, 2000n]) {
			expect(hooks.requested(producer).asks()).toEqual([]);
			expect(await read()).toBe(item);
		}
		const next = read();
		expect(await settled(next)).toBe(false);
		expect(hooks.requested(producer).asks()).toEqual([8000n]);
		hooks.requested(producer).refuseTime(8000n, new NotFound("time 8000"));
		await expect(next).rejects.toBeInstanceOf(NotFound);
		requests.close();
	}
});

// Mirrors the Rust `a_sealed_copy_asks_for_no_dropped_final_group`.
test("a sealed copy asks for no dropped final group", async () => {
	const { producer, requests } = short();
	seal(producer);
	hooks.dropTrackGroups(producer, 2001n, 8001n, { reason: "drop" });
	const reader = producer.subscribe({
		ranges: [{ ...LATEST_RANGE, order: "ascending" }],
	});
	expect((await reader.recvGroup())?.start).toBe(2000n);
	expect(hooks.requested(producer).asks()).toEqual([]);
	requests.close();
});

// Until the final group's first frame nothing says the groups below it are too old for the join.
test("a live join on a sealed copy waits for the final group's first frame", async () => {
	const { producer, requests, reader } = sealedShort(Duration.millis(1_000));
	const next = reader.recvGroup();
	const last = hooks.createFetched(producer, 8000n);
	expect(await settled(next)).toBe(false);
	expect(hooks.requested(producer).asks()).toEqual([8000n]);
	last.writeFrame(textFrame("x", Timestamp.fromMillis(8000)));
	last.finish();
	// Group 2000 may reach right up to it.
	expect([(await next)?.start, (await reader.recvGroup())?.start]).toEqual([2000n, 8000n]);
	expect(hooks.requested(producer).asks()).toEqual([]);
	requests.close();
});

// The copy knew its live edge long before it ended, but the join starts from the final group, so what it
// already held stays judged by the max.
test("a late live join on a sealed copy skips the backlog below its final group", async () => {
	const producer = receivedTrack({ timescale: Timescale.MILLI });
	const requests = producer.requests();
	hooks.awaitEdge(producer);
	putGroup(producer, 0n, 0);
	hooks.reportLatest(producer, {});
	for (const key of [3000n, 4000n, 5000n]) putGroup(producer, key, Number(key));
	seal(producer);
	const reader = producer.subscribe({ ranges: [{ start: { live: { min: null, max: Duration.millis(1_000) } } }] });
	const next = reader.recvGroup();
	const last = hooks.createFetched(producer, 8000n);
	last.writeFrame(textFrame("x", Timestamp.fromMillis(8000)));
	last.finish();
	expect((await next)?.start).toBe(8000n);
	expect(drain(reader)).toEqual([5000n]);
	requests.close();
});

// A live join on an ended copy starts at the final group its upstream names, not at the edge an earlier
// answer named, below which it would report history it never asked for as given up. Mirrors the Rust
// `a_late_live_join_on_a_sealed_copy_starts_at_its_final_group`.
test("a late live join on a sealed copy starts at its final group", async () => {
	for (const updated of [false, true]) {
		const producer = receivedTrack({ timescale: Timescale.MILLI });
		const requests = producer.requests();
		hooks.awaitEdge(producer);
		putGroup(producer, 0n, 0);
		hooks.reportLatest(producer, {});
		for (const key of [3000n, 4000n, 5000n]) putGroup(producer, key, Number(key));
		seal(producer);
		const reader = producer.subscribe(updated ? { ranges: [{ start: 5000n, end: 5000n }] } : {});
		if (updated) reader.update({});
		const next = reader.recvGroup();
		const last = hooks.createFetched(producer, 8000n);
		last.writeFrame(textFrame("x", Timestamp.fromMillis(8000)));
		last.finish();
		expect((await next)?.start).toBe(8000n);
		expect(hooks.servingResolved(reader)[0]?.start).toBe(8000n);
		expect(hooks.tryDrop(reader)).toBeUndefined();
		expect(drain(reader)).toEqual([]);
		requests.close();
	}
});

// Upstream refusing to name the tail fails the join with its error, rather than answering it with the
// newest group held, and the copy serves on.
test("a live join on a sealed copy fails with the refusal of its tail", async () => {
	const { producer, requests, reader } = sealedShort();
	const next = reader.recvGroup();
	hooks.requested(producer).refuseTime(8000n, new NotFound("time 8000"));
	await expect(next).rejects.toBeInstanceOf(NotFound);
	const held = producer.subscribe({ ranges: [{ start: 2000n, end: 2000n }] });
	expect((await held.recvGroup())?.start).toBe(2000n);
	requests.close();
});

test("a group-only report clears the previous Object ID for the same group", () => {
	const producer = receivedTrack();
	const reader = producer.subscribe();
	hooks.reportedGroup(producer, 4n, 9n);
	expect(hooks.peekLargest(reader).reported).toEqual({ groupId: 4n, objectId: 9n });
	hooks.reportedGroup(producer, 4n);
	expect(hooks.peekLargest(reader).reported).toBeUndefined();
	reader.close();
	producer.close();
});

// The final group reported but never delivered: a live join waits on it, even when the answer only
// repeats what the live subscription heard before the end. Mirrors the Rust
// `a_sealed_copy_takes_an_answer_its_live_subscription_heard`, whose unlimited read fetches it here.
test("a sealed copy takes an answer its live subscription heard", async () => {
	const { producer, requests } = short();
	hooks.reportedGroup(producer, 8000n);
	hooks.timeStarts(producer, new Map([[8000n, 2000n]]));
	seal(producer);
	const reader = producer.subscribe({
		ranges: [{ start: { live: { min: null, max: Duration.millis(1_000) } }, order: "ascending" }],
	});
	const next = reader.recvGroup();
	expect(await settled(next)).toBe(false);
	expect(hooks.requested(producer).asks()).toEqual([8000n]);
	hooks.timeStarts(producer, new Map([[8000n, 2000n]]));
	expect(await settled(next)).toBe(true);
	expect((await next)?.start).toBe(0n);
	expect(hooks.requested(producer).asks()).toEqual([]);
	requests.close();
});

// A session that recovers nothing more leaves the join the newest group held.
test("a live join on a sealed copy nobody serves starts at the newest group held", async () => {
	const { requests, reader } = sealedShort();
	const next = reader.recvGroup();
	requests.close();
	expect((await next)?.start).toBe(2000n);
	expect(await reader.recvGroup()).toBeUndefined();
});

// A group still in flight when the subscription ended may refine the end, but no subscription
// feeds the tail `cacheTrack` cleared anymore.
test("an end refined after the subscription ended owes no tail", async () => {
	const producer = new TrackProducer("test", {});
	hooks.receiveTrack(producer);
	const history = producer.subscribe(
		withMax({
			ranges: [{ start: 0n }],
			delay: { max: Duration.millis(60_000) },
		}),
	);
	const group = hooks.createEmpty(producer, 2n);
	group.writeFrame({ payload: new Uint8Array([1]), timestamp: Timestamp.unscaled(group.start) });
	group.finish();
	hooks.endTrack(producer, { group: 3n, frame: 0 });
	hooks.cacheTrack(producer);
	hooks.endTrack(producer, { group: 2n, frame: 1 });
	const live = producer.subscribe(withMax({ ranges: [{ start: 2n }], delay: { max: Duration.millis(60_000) } }));
	expect((await live.recvGroup())?.start).toBe(2n);
	const next = live.recvGroup();
	expect(await settled(next)).toBe(true);
	expect(await next).toBeUndefined();
	history.close();
	live.close();
	producer.close();
});

test("without a declared start, the first arrival stands in for it", async () => {
	const producer = new TrackProducer("test", {});
	const reader = producer.subscribe({ ranges: [{}] });
	hooks.endTrack(producer, { group: 3n, frame: 0 });
	const group = hooks.createEmpty(producer, 2n);
	group.finish();
	expect((await reader.recvGroup())?.start).toBe(2n);
	expect(await reader.recvGroup()).toBeUndefined();
	producer.finish();
	producer.close();
});

test("a source start follows the current requested floor after an update", async () => {
	const producer = new TrackProducer("test", {});
	const reader = producer.subscribe({ ranges: [{ start: 5n }] });
	try {
		hooks.receiveTrack(producer);
		// Its wire starts a time anchor at the group starting there, so each start is a fixed floor.
		hooks.startsAtKeys(producer);
		hooks.startTrack(producer, { start: 6n, requested: 5n });
		expect(hooks.sourceStart(reader)).toBe(6n);
		const lower = producer.subscribe({ ranges: [{ start: 2n }] });
		try {
			expect(hooks.sourceStart(lower)).toBe(2n);
			expect(hooks.sourceStart(reader)).toBe(5n);
		} finally {
			const restored = producer.subscription.changed();
			lower.close();
			await restored;
		}
		expect(hooks.sourceStart(reader)).toBe(6n);
		const raised = producer.subscription.changed();
		reader.update({ ranges: [{ start: 9n }] });
		await raised;
		expect(hooks.sourceStart(reader)).toBe(9n);
	} finally {
		reader.close();
		producer.finish();
		producer.close();
	}
});

// SUBSCRIBE_START answers the floor its SUBSCRIBE asked for, so it holds only while the demand
// keeps that floor: a lowered floor owes the groups it newly asks for.
test("a pending tail owes from SUBSCRIBE_START while the demand keeps its floor", async () => {
	const producer = new TrackProducer("test", {});
	const reader = producer.subscribe(
		withMax({
			delay: { max: Duration.millis(60_000) },
			ranges: [{ start: 1n }],
		}),
	);
	hooks.receiveTrack(producer);
	hooks.startTrack(producer, { start: 3n, requested: 1n });
	hooks.endTrack(producer, { group: 4n, frame: 0 });
	const group = hooks.createEmpty(producer, 3n);
	group.finish();
	expect((await reader.recvGroup())?.start).toBe(3n);
	expect(await reader.recvGroup()).toBeUndefined();

	const lower = producer.subscribe(
		withMax({
			delay: { max: Duration.millis(60_000) },
			ranges: [{ start: 0n }],
		}),
	);
	expect((await lower.recvGroup())?.start).toBe(3n);
	const next = lower.recvGroup();
	expect(await settled(next)).toBe(false);
	producer.finish();
	producer.close();
	expect(await next).toBeUndefined();
});

// The wire's end can land after the highest group, with lower groups still owed.
test("an end after the highest group holds the reader at the hole", async () => {
	const producer = hooks.pendingTrack("test");
	const reader = producer.subscribe({ ranges: [{}] });
	hooks.receiveTrack(producer);
	hooks.startTrack(producer, { start: 0n });
	const high = hooks.createEmpty(producer, 2n);
	high.finish();
	expect((await reader.recvGroup())?.start).toBe(2n);
	const next = reader.recvGroup();

	hooks.endTrack(producer, { group: 3n, frame: 0 });
	expect(await settled(next)).toBe(false);
	for (const key of [0n, 1n]) {
		const low = hooks.createEmpty(producer, key);
		low.finish();
	}
	expect((await next)?.start).toBe(1n);
	expect((await reader.recvGroup())?.start).toBe(0n);
	expect(await reader.recvGroup()).toBeUndefined();
	producer.finish();
	producer.close();
});

// A group the tail still owed was cut off, so readers get the abort rather than a clean end
// without it.
test("an abort errors a pending tail short of a group", async () => {
	const { producer, reader, write } = pendingTail(2n);
	write(1n);
	expect((await reader.recvGroup())?.start).toBe(1n);
	const next = reader.recvGroup();
	expect(await settled(next)).toBe(false);

	hooks.abortTrack(producer, new Error("dropped"));
	await expect(next).rejects.toThrow("dropped");
});

test("an abort after a full tail ends cleanly", async () => {
	const { producer, reader, write } = pendingTail(2n);
	write(1n);
	write(0n);
	hooks.abortTrack(producer, new Error("dropped"));
	expect((await reader.recvGroup())?.start).toBe(1n);
	expect((await reader.recvGroup())?.start).toBe(0n);
	expect(await reader.recvGroup()).toBeUndefined();
	expect(await reader.closed).toBeNull();
});

// A gap the grace already gave up on was lost before the abort, not cut off by it, so readers
// end cleanly. Within the grace, the same abort errors them.
for (const [waited, clean] of [
	[500, false],
	[1000, true],
] as const) {
	test(`an abort ${waited}ms after a hole opened ${clean ? "ends" : "errors"} a pending tail`, async () => {
		const clock = manualTime(0);
		// A latest join's zero max waits the default grace, a second, for the hole.
		// It joins at group 0, read before group 2 arrives above the hole.
		const { producer, reader, write } = pendingTail(3n, Subscription.default());
		write(0n);
		expect((await reader.recvGroup())?.start).toBe(0n);
		write(2n);
		expect((await reader.recvGroup())?.start).toBe(2n);
		const next = reader.recvGroup();
		expect(await settled(next)).toBe(false);

		clock.set(waited);
		hooks.abortTrack(producer, new Error("dropped"));
		if (clean) expect(await next).toBeUndefined();
		else await expect(next).rejects.toThrow("dropped");
	});
}

// Judged by what arrived, not by the cache, so an evicted group still counts.
test("an evicted group still fills a pending tail", async () => {
	const clock = manualTime(0);
	const { producer, reader, write } = pendingTail(3n);
	for (const key of [0n, 1n]) {
		write(key);
		expect((await reader.recvGroup())?.start).toBe(key);
	}
	clock.set(CACHE_WINDOW_MS + 1000);
	write(2n);
	expectEvicted(producer, [0n, 1n, 2n], [0n, 1n]);
	// A late subscriber replays only what the cache still holds.
	expect(producer.subscribe({ ranges: [{}] }).tryRecvGroup()?.start).toBe(2n);
	expect((await reader.recvGroup())?.start).toBe(2n);
	expect(await reader.recvGroup()).toBeUndefined();
	producer.finish();
	producer.close();
});

// SUBSCRIBE_DROP says the publisher gave the range up, so the tail owes nothing there: readers
// end at the boundary, and a later abort cut nothing off.
for (const abort of [false, true]) {
	test(`a dropped range ends a pending tail cleanly${abort ? " despite a later abort" : ""}`, async () => {
		const { producer, reader, write } = pendingTail(3n);
		write(2n);
		expect((await reader.recvGroup())?.start).toBe(2n);
		const next = reader.recvGroup();
		expect(await settled(next)).toBe(false);

		hooks.dropTrackGroups(producer, 0n, 2n, { reason: "drop" });
		if (abort) hooks.abortTrack(producer, new Error("dropped"));
		expect(await next).toBeUndefined();
		if (abort) expect(await reader.closed).toBeNull();
		else expect(reader.closed.peek()).toBeUndefined();
		producer.finish();
		producer.close();
	});
}

// A group the track's max age gave up stays given up when the reader widens its budget, even once
// the edge that aged it is gone: the publisher's bound, not the reader's budget, judged it. Group 0
// is 1.6s behind the edge past the reader's cap, and below the cap only 0.9s behind group 1. Mirrors
// the Rust `a_capped_reader_keeps_a_group_past_max_age_given_up_on_widening`.
test("a capped reader keeps a group past max age given up on widening", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.millis(1000) });
	stampGroup(producer, 0n, 0);
	stampGroup(producer, 1n, 900);
	const edge = hooks.createEmpty(producer, 2n);
	edge.writeFrame({ payload: enc.encode("2500"), timestamp: Timestamp.fromMillis(2500) });
	const subscriber = producer
		.subscribe(withMax({ delay: { max: Duration.millis(100) } }))
		.withRange({ end: { excluded: 2n } });
	// Named at the max age, so a peer reading it is settled however wide its budget.
	expect(hooks.tryRecvGroup(subscriber, true)).toEqual({
		kind: "drop",
		start: 0n,
		end: 1n,
		reason: "old",
		maxAge: 1000,
	});
	expect(drainGroups(subscriber)).toEqual([1n]);

	edge.abort();
	subscriber.update(withMax({ delay: { max: Duration.millis(10_000) } }));
	expect(drainGroups(subscriber)).toEqual([]);
	producer.close();
});

// A group skipped as stale under the current budget is not one the reader may still hand out,
// until the budget widens past the one it was judged under. Mirrors the Rust test.
test("a stale skip may be taken only once the budget widens", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const subscriber = hooks.serves(producer.subscribe(withMax({ delay: { max: Duration.millis(1500) } })));
	stampGroup(producer, 0n, 0);
	expect(drainGroups(subscriber)).toEqual([0n]);
	for (const [key, ms] of [
		[1n, 1000],
		[2n, 2000],
		[3n, 3000],
		[4n, 6000],
	] as const) {
		stampGroup(producer, key, ms);
	}
	expect(drainGroups(subscriber)).toEqual([4n, 3n]);
	expect(hooks.taking(subscriber)(0n)).toBe(false);
	expect(hooks.taking(subscriber)(1n)).toBe(false);
	expect(hooks.taking(subscriber)(5n)).toBe(true);

	subscriber.update(withMax({ delay: { max: Duration.millis(10_000) } }));
	expect(hooks.taking(subscriber)(1n)).toBe(true);
	expect(drainGroups(subscriber)).toEqual([2n, 1n]);
	expect(hooks.taking(subscriber)(1n)).toBe(false);
	producer.close();
});

// A stale skip stays one the reader may not hand out once the groups that convicted it leave the
// cache: the walk passed it, and only a widening offers it again. Mirrors the Rust test.
test("a stale skip may not be taken once its successors leave", async () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	try {
		const window = CACHE_WINDOW_MS;
		const subscriber = hooks.serves(producer.subscribe(withMax({ delay: { max: Duration.millis(4 * window) } })));
		for (const [key, ms] of [
			[1n, window],
			[2n, 2 * window],
			[3n, 3 * window],
			[4n, 10 * window],
		] as const) {
			stampGroup(producer, key, ms);
		}
		// Groups 1 and 2 reach 2 and 3 windows, at least 4 behind the edge.
		expect(drainGroups(subscriber)).toEqual([4n, 3n]);

		// Another reader keeps group 1 cached while 2 and 3 idle out, leaving the edge to bound
		// its reach.
		await clock.advanceTo(10_000 + window - 1);
		const keeper = hooks.serves(
			producer.subscribe(withMax({ order: "ascending", delay: { max: null }, ranges: [{ start: 1n, end: 2n }] })),
		);
		expect(keeper.tryRecvGroup()?.start).toBe(1n);
		await clock.advanceTo(10_000 + window + SWEEP_LAG_MS + 1);
		await settle();
		expect(hooks.holdsGroup(subscriber, 1n, true)).toBe(true);
		expect(hooks.holdsGroup(subscriber, 2n, false)).toBe(false);
		expect(hooks.holdsGroup(subscriber, 3n, false)).toBe(false);
		expect(hooks.taking(subscriber)(1n)).toBe(false);

		subscriber.update(withMax({ delay: { max: Duration.millis(100 * window) } }));
		expect(hooks.taking(subscriber)(1n)).toBe(true);
		keeper.close();
	} finally {
		producer.close();
	}
});

// Re-offered under a budget the track's max age bounds, a group still stale there is final: the
// reader may not hand it out, though its skip is no longer recorded, nor once the groups that
// convicted it leave the cache. Mirrors the Rust test.
test("a stale skip at the max age bound may not be taken", async () => {
	const clock = manualTime(10_000);
	const window = CACHE_WINDOW_MS;
	const producer = new TrackProducer("test", {
		timescale: Timescale.MILLI,
		maxAge: Duration.millis(5 * window),
	});
	try {
		const subscriber = producer.subscribe(withMax({ delay: { max: Duration.millis(4 * window) } }));
		for (const [key, ms] of [
			[1n, window],
			[2n, 2 * window],
			[3n, 3 * window],
			[4n, 10 * window],
		] as const) {
			stampGroup(producer, key, ms);
		}
		expect(drainGroups(subscriber)).toEqual([4n, 3n]);

		subscriber.update(withMax({ delay: { max: Duration.millis(100 * window) } }));
		expect(drainGroups(subscriber)).toEqual([]);
		expect(hooks.taking(subscriber)(1n)).toBe(false);
		expect(hooks.taking(subscriber)(2n)).toBe(false);

		// A cache hit keeps group 1 cached while 2 and 3 idle out: past the max age, no read of it,
		// bounded or not, hands it out.
		await clock.advanceTo(10_000 + window - 1);
		const keeper = hooks.cachedGroup(subscriber, 1n);
		expect(keeper?.start).toBe(1n);
		await clock.advanceTo(10_000 + window + SWEEP_LAG_MS + 1);
		await settle();
		expect(hooks.holdsGroup(subscriber, 1n, true)).toBe(true);
		expect(hooks.holdsGroup(subscriber, 3n, false)).toBe(false);
		expect(hooks.taking(subscriber)(1n)).toBe(false);
		keeper?.close();
	} finally {
		producer.close();
	}
});

// Groups stale at the max age bound are settled as handed out, and compacted like them: sparse
// lower groups arriving after a newer one leave the reader's record as small as it was.
test("final stale skips do not grow the delivery record", () => {
	const producer = new TrackProducer("test", { maxAge: Duration.ZERO });
	const subscriber = producer.subscribe();
	hooks.createEmpty(producer, 100n).finish();
	expect(drainGroups(subscriber)).toEqual([100n]);
	for (let key = 99n; key > 0n; key -= 2n) {
		hooks.createEmpty(producer, key).finish();
		expect(drainGroups(subscriber)).toEqual([]);
	}
	expect(hooks.deliveredRuns(subscriber)).toBeLessThanOrEqual(1);
	producer.close();
});

// A read already parked when the budget widens wakes for the re-offer.
test("a widened maxDelay wakes a parked read", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const subscriber = hooks.serves(producer.subscribe(withMax({ delay: { max: Duration.millis(1500) } })));
	stampGroup(producer, 0n, 0);
	expect(drainGroups(subscriber)).toEqual([0n]);
	for (const [key, ms] of [
		[1n, 1000],
		[2n, 2000],
		[3n, 6000],
	] as const) {
		stampGroup(producer, key, ms);
	}
	// Group 1 reaches 2s, 4s behind the 6s edge.
	expect(drainGroups(subscriber)).toEqual([3n, 2n]);

	const parked = subscriber.recvGroup();
	subscriber.update(withMax({ delay: { max: Duration.millis(10_000) } }));
	expect((await parked)?.start).toBe(1n);
	producer.close();
});

test("widening past the skip limit retries exact keys without replaying their neighbours", () => {
	manualTime(0);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const reader = hooks.serves(producer.subscribe(withMax({ delay: { max: Duration.millis(10) } })));
	// The real cap, then one a few batches pass.
	const limit = 64;
	expect(hooks.limitSkips(reader, limit)).toBe(MAX_RUNS);
	try {
		stampGroup(producer, 0n, 0);
		expect(drainGroups(reader)).toEqual([0n]);
		// Each batch skips its first group and hands out the other two.
		for (let i = 0; i < limit + 2; i++) {
			const first = 3 * i + 1;
			stampGroup(producer, BigInt(first), i * 30 + 1);
			stampGroup(producer, BigInt(first + 1), i * 30 + 5);
			stampGroup(producer, BigInt(first + 2), i * 30 + 30);
			expect(drainGroups(reader)).toEqual([BigInt(first + 2), BigInt(first + 1)]);
		}
		reader.update(withMax({ delay: { max: null } }));
		const recovered = drainGroups(reader);
		expect(recovered.length).toBe(limit);
		expect(recovered.every((key, i) => key === BigInt(3 * (limit + 1 - i) + 1))).toBe(true);
	} finally {
		reader.close();
		producer.close();
	}
});

test("a widening refetches a stale skip after cache eviction and a delivery fold", async () => {
	const clock = manualTime(0);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const requests = producer.requests();
	const reader = hooks.serves(producer.subscribe(withMax({ delay: { max: Duration.millis(10) } })));
	try {
		stampGroup(producer, 0n, 0);
		expect(drainGroups(reader)).toEqual([0n]);
		stampGroup(producer, 1n, 1);
		stampGroup(producer, 2n, 5);
		stampGroup(producer, 3n, 30);
		expect(drainGroups(reader)).toEqual([3n, 2n]);
		stampGroup(producer, 4n, 60);
		expect(drainGroups(reader)).toEqual([4n]);
		await clock.advanceTo(2 * CACHE_WINDOW_MS);
		expect(hooks.producerHoldsGroup(producer, 1n)).toBe(false);
		reader.update(withMax({ delay: { max: null } }));
		expect(drainGroups(reader)).toEqual([]);
		using fill = await requests.requestedFill();
		if (!fill) throw new Error("expected the stale skip");
		expect([fill.start, fill.end]).toEqual([1n, 2n]);
		const group = fill.accept(1n);
		if (!group) throw new Error("expected group 1");
		group.writeFrame(textFrame("1", Timestamp.fromMillis(1)));
		group.finish();
		expect(drainGroups(reader)).toEqual([1n]);
	} finally {
		reader.close();
		requests.close();
		producer.close();
	}
});

test("a refill that goes stale before consumption lets sparse delivery fold", async () => {
	manualTime(0);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const requests = producer.requests();
	const reader = hooks.serves(producer.subscribe(withMax({ delay: { max: Duration.millis(10) } })));
	try {
		stampGroup(producer, 0n, 0);
		expect(drainGroups(reader)).toEqual([0n]);
		stampGroup(producer, 2n, 2);
		expect(drainGroups(reader)).toEqual([2n]);
		using fill = await requests.requestedFill();
		if (!fill) throw new Error("expected a miss");
		const answer = fill.accept(1n);
		if (!answer) throw new Error("expected group 1");
		answer.writeFrame(textFrame("1", Timestamp.fromMillis(1)));
		answer.finish();
		// The fill has answered, but group 1 ages past its budget before the next read.
		for (let key = 4n; key <= 64n; key += 2n) {
			hooks.skipTrackGroups(producer, key - 1n, key);
			stampGroup(producer, key, Number(key) * 10);
			expect(drainGroups(reader)).toEqual([key]);
		}
		expect(hooks.deliveredRuns(reader)).toBeLessThanOrEqual(3);
		reader.update(withMax({ delay: { max: null } }));
		expect(drainGroups(reader)).toEqual([1n]);
	} finally {
		reader.close();
		requests.close();
		producer.close();
	}
});

test("an evicted stale skip lets the delivered gaps fold", () => {
	const time = manualTime(1_000);
	const producer = new TrackProducer("test", {
		timescale: Timescale.MILLI,
		maxAge: Duration.millis(30_000),
	});
	const subscriber = hooks.serves(producer.subscribe(withMax({ delay: { max: Duration.millis(10) } })));
	stampGroup(producer, 0n, 0);
	expect(drainGroups(subscriber)).toEqual([0n]);
	// Group 1 reaches 5ms, past the 10ms budget behind the 30ms edge.
	stampGroup(producer, 1n, 1);
	stampGroup(producer, 2n, 5);
	stampGroup(producer, 3n, 30);
	expect(drainGroups(subscriber)).toEqual([3n, 2n]);

	// Past the cache window, so the next write evicts group 1.
	time.set(1_000 + 2 * CACHE_WINDOW_MS);
	let most = 0;
	for (let key = 4n; key < 300n; key++) {
		// Every third group never arrives.
		if (key % 3n === 1n) continue;
		stampGroup(producer, key, Number(key) + 30);
		expect(drainGroups(subscriber)).toEqual([key]);
		most = Math.max(most, hooks.deliveredRuns(subscriber));
	}
	expect(most).toBeLessThan(10);
});

// A re-offer never hands out a group below a floor raised in the same update.
test("a widened maxDelay re-offers nothing below a raised floor", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const subscriber = hooks.serves(producer.subscribe(withMax({ delay: { max: Duration.millis(1500) } })));
	stampGroup(producer, 0n, 0);
	expect(drainGroups(subscriber)).toEqual([0n]);
	for (const [key, ms] of [
		[1n, 1000],
		[2n, 2000],
		[3n, 3000],
		[4n, 6000],
	] as const) {
		stampGroup(producer, key, ms);
	}
	expect(drainGroups(subscriber)).toEqual([4n, 3n]);

	subscriber.update(withMax({ delay: { max: Duration.millis(10_000) }, ranges: [{ start: 2n }] }));
	expect(drainGroups(subscriber)).toEqual([2n]);
	producer.close();
});

// A stale skip a drop-reading cursor has not reported yet is withdrawn when a widening re-offers
// its group, so the reader never gets both the group and its drop.
for (const reported of [false, true]) {
	test(`a widened maxDelay re-offers a stale group after its drop was ${reported ? "reported" : "pending"}`, () => {
		const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
		const subscriber = hooks.serves(
			hooks.serves(producer.subscribe(withMax({ delay: { max: Duration.millis(1500) } }))),
		);
		expect(hooks.tryDrop(subscriber)).toBeUndefined();
		stampGroup(producer, 0n, 0);
		expect(drainGroups(subscriber)).toEqual([0n]);
		for (const [key, ms] of [
			[1n, 1000],
			[2n, 2000],
			[3n, 6000],
		] as const) {
			stampGroup(producer, key, ms);
		}
		// Group 1 reaches 2s, 4s behind the 6s edge.
		expect(drainGroups(subscriber)).toEqual([3n, 2n]);

		if (reported) {
			expect(hooks.tryDrop(subscriber)).toMatchObject({ start: 1n, end: 2n });

			expect(hooks.tryDrop(subscriber)).toBeUndefined();
		}
		subscriber.update(withMax({ delay: { max: Duration.millis(10_000) } }));
		expect(drainGroups(subscriber)).toEqual([1n]);
		expect(hooks.tryDrop(subscriber)).toBeUndefined();
		producer.close();
	});
}

// The lite publisher unreports a stale skip below an idle SUBSCRIBE_START, which never went out, so a
// widening still offers its cached group.
test("an unreported stale skip below an idle start is left to a widening", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const subscriber = hooks.serves(producer.subscribe(withMax({ delay: { max: Duration.millis(1500) } })));
	expect(hooks.tryDrop(subscriber)).toBeUndefined();
	stampGroup(producer, 0n, 0);
	stampGroup(producer, 1n, 1000);
	stampGroup(producer, 2n, 6000);
	// Groups 0 and 1 reach 1s and 6s; only group 0 is 1.5s behind the 6s edge.
	expect(drainGroups(subscriber)).toEqual([2n, 1n]);
	expect(hooks.tryDrop(subscriber)).toMatchObject({ start: 0n, end: 1n });

	// SUBSCRIBE_START resolved at group 1 with the skip still held for it.
	hooks.wire(subscriber).untell(0n, 1n);
	expect(hooks.tryDrop(subscriber)).toBeUndefined();

	subscriber.update(withMax({ delay: { max: Duration.millis(10_000) } }));
	expect(drainGroups(subscriber)).toEqual([0n]);
	expect(hooks.tryDrop(subscriber)).toBeUndefined();
	producer.close();
});

// A widening that covers only the newer of two skipped groups hands it out without folding the
// older one into the delivered floor: a further widening still re-offers it.
test("a partial maxDelay widening keeps the older skip owed", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const subscriber = hooks.serves(producer.subscribe(withMax({ delay: { max: Duration.millis(1500) } })));
	stampGroup(producer, 0n, 0);
	expect(drainGroups(subscriber)).toEqual([0n]);
	for (const [key, ms] of [
		[1n, 1000],
		[2n, 2000],
		[3n, 4000],
	] as const) {
		stampGroup(producer, key, ms);
	}
	expect(drainGroups(subscriber)).toEqual([3n, 2n]);
	for (const [key, ms] of [
		[4n, 5000],
		[5n, 6000],
		[6n, 9000],
	] as const) {
		stampGroup(producer, key, ms);
	}
	expect(drainGroups(subscriber)).toEqual([6n, 5n]);

	// Group 4 reaches 6s, 3s behind the 9s edge; group 1 reaches 2s, 7s behind.
	subscriber.update(withMax({ delay: { max: Duration.millis(4000) } }));
	expect(drainGroups(subscriber)).toEqual([4n]);
	subscriber.update(withMax({ delay: { max: Duration.millis(10_000) } }));
	expect(drainGroups(subscriber)).toEqual([1n]);
	producer.close();
});

for (const ratio of [undefined, 0]) {
	test(`reading a shed front requests refresh only when opted in (${ratio})`, async () => {
		const producer = new TrackProducer("test", { refresh: { ratio } });
		const subscriber = producer.subscribe();
		const ordered = subscriber.ordered();
		const group = hooks.appendNext(producer);
		const consumer = await ordered.nextGroup();
		if (!consumer) throw new Error("missing group");
		for (let index = 0; index < 40; index++)
			group.writeFrame({ payload: new Uint8Array(1024 * 1024), timestamp: Timestamp.unscaled(group.start) });
		await expect(consumer.readFrame()).rejects.toMatchObject({ code: StreamCode.Evicted });
		expect(asked(producer)).toBe(ratio === undefined ? undefined : 1n);
		const joiner = producer.subscribe();
		expect(asked(producer)).toBe(ratio === undefined ? undefined : 1n);

		joiner.close();
		subscriber.close();
		producer.finish();
		producer.close();
	});
}

// A first frame written in chunks sheds its own head without advancing the group's start.
test("reading a shed frame head requests refresh", async () => {
	const producer = new TrackProducer("test", { refresh: { ratio: 0 } });
	const subscriber = producer.subscribe();
	const ordered = subscriber.ordered();
	const group = hooks.appendNext(producer);
	const consumer = await ordered.nextGroup();
	if (!consumer) throw new Error("missing group");
	const MiB = 1024 * 1024;
	const frame = group.createFrame({ size: 40 * MiB, timestamp: Timestamp.unscaled(group.start) });
	for (let index = 0; index < 40; index++) frame.write(new Uint8Array(MiB));
	frame.finish();
	await expect(consumer.readFrame()).rejects.toMatchObject({ code: StreamCode.Evicted });
	expect(asked(producer)).toBe(1n);
	subscriber.close();
	producer.finish();
	producer.close();
});

// An appended first group skips every key below it, down to 0: a time-keyed track's first group
// starts at its wall-clock time, and a reader asking from the oldest group must not wait on the
// keys below it. Mirrors the Rust `appending_the_first_group_skips_everything_below`.
test("an appended first group skips everything below it", () => {
	const producer = new TrackProducer("test", {});
	producer.accept({ timescale: Timescale.MILLI, maxAge: null });
	const reader = producer.subscribe(withMax({ delay: { max: null } }));
	hooks.appendEmpty(producer, Timestamp.fromMillis(5)).finish();
	expect(hooks.tryRecvGroup(reader, true)).toMatchObject({ kind: "drop", start: 0n, end: 5n, reason: "skip" });
	expect(hooks.tryRecvGroup(reader, true)).toMatchObject({ kind: "group" });
	expect(hooks.tryRecvGroup(reader, true)).toEqual({ kind: "idle" });
});

// An append after a created first group skips from 0, not from the created group: nothing below it
// was produced. Mirrors the Rust `appending_after_a_created_group_skips_from_zero`.
test("an append after a created group skips from zero", () => {
	const producer = new TrackProducer("test", {});
	producer.accept({ maxAge: null });
	const reader = producer.subscribe(withMax({ delay: { max: null } }));
	hooks.createEmpty(producer, 3n).finish();
	hooks.appendNext(producer).finish();
	expect(hooks.tryRecvGroup(reader, true)).toMatchObject({ kind: "drop", start: 0n, end: 3n, reason: "skip" });
});

// Creating a group says nothing about the gap it leaves: groups may be created out of order. An
// append says the producer will not go back, so it skips every hole below it that was never
// produced, around a drop already given and reported, which stays final. A received copy's groups arrive in any
// order, so its gap is not skipped. Mirrors Rust.
test("an append skips the holes created groups left below it", () => {
	const producer = new TrackProducer("test", {});
	producer.accept({ maxAge: null });
	const reader = producer.subscribe(withMax({ delay: { max: null } }));
	const drain = () => {
		const got: unknown[] = [];
		for (
			let next = hooks.tryRecvGroup(reader, true);
			next.kind !== "idle";
			next = hooks.tryRecvGroup(reader, true)
		) {
			if (next.kind === "group") got.push(next.group.start);
			else if (next.kind === "drop") got.push([next.start, next.end, next.reason === "skip"]);
			else throw new Error(`unexpected ${next.kind}`);
		}
		return got;
	};
	hooks.createEmpty(producer, 0n).finish();
	hooks.dropTrackGroups(producer, 2n, 3n, { reason: "drop" });
	hooks.createEmpty(producer, 4n).finish();
	expect(drain()).toEqual([[2n, 3n, false], 4n, 0n]);

	hooks.appendNext(producer).finish();
	expect(drain()).toEqual([[1n, 2n, true], [3n, 4n, true], 5n]);

	// The next append only names what was left since this one.
	hooks.createEmpty(producer, 7n).finish();
	hooks.appendNext(producer).finish();
	expect(drain()).toEqual([[6n, 7n, true], 8n, 7n]);

	const copy = new TrackProducer("test", {});
	hooks.receiveTrack(copy);
	copy.accept({ maxAge: null });
	const late = copy.subscribe(withMax({ delay: { max: null } }));
	hooks.createEmpty(copy, 0n).finish();
	hooks.createEmpty(copy, 2n).finish();
	hooks.appendNext(copy).finish();
	expect(hooks.tryRecvGroup(late, true)).toMatchObject({ kind: "group" });
	expect(hooks.tryRecvGroup(late, true)).toMatchObject({ kind: "group" });
	expect(hooks.tryRecvGroup(late, true)).toMatchObject({ kind: "group" });
	expect(hooks.tryRecvGroup(late, true)).toEqual({ kind: "idle" });
});

// A group's end may equal its start or its last frame timestamp, and no lower. Mirrors the Rust
// `finish_at`.
test("a group's end is at or above its start and its last frame", () => {
	const producer = new TrackProducer("test", {});
	producer.accept({ timescale: Timescale.MILLI, maxAge: null });
	const write = (start: number, frames: number[]) => {
		const group = hooks.createEmpty(producer, BigInt(start));
		for (const ms of frames) group.writeFrame(textFrame("x", Timestamp.fromMillis(ms)));
		return group;
	};
	expect(() => write(1000, []).finishAt(999n)).toThrow(TimestampMismatch);
	expect(write(2000, []).finishAt(2000n).consume().end).toBe(2000n);
	expect(() => write(3000, [3000, 3033, 3100]).finishAt(3099n)).toThrow(TimestampMismatch);
	expect(write(4000, [4000, 4033, 4100]).finishAt(4100n).consume().end).toBe(4100n);
	// A streamed frame keeps its own scale, which the end is compared in the track's.
	const streamed = hooks.createEmpty(producer, 5000n);
	const frame = streamed.createFrame({ size: 1, timestamp: Timestamp.fromMicros(5_100_000) });
	frame.write(new Uint8Array([1]));
	frame.finish();
	expect(() => streamed.finishAt(5099n)).toThrow(TimestampMismatch);
	expect(streamed.finishAt(5100n).consume().end).toBe(5100n);
});

// A late group created out of order reaches a reader, since creating a group skips nothing.
test("a late local group reaches a reader, since creating out of order skips nothing", () => {
	const producer = new TrackProducer("test", {});
	producer.accept({ maxAge: null });
	hooks.createEmpty(producer, 0n).finish();
	hooks.createEmpty(producer, 2n).finish();
	const reader = producer.subscribe(withMax({ delay: { max: null }, order: "ascending" }));
	hooks.createEmpty(producer, 1n).finish();
	const got: bigint[] = [];
	for (let group = reader.tryRecvGroup(); group; group = reader.tryRecvGroup()) got.push(group.start);
	expect(got).toEqual([0n, 1n, 2n]);
});

// Declared skips up to the end settle it, as written groups would: an open-range reader ends after
// the groups below, and the track's outcome resolves. Mirrors the Rust `TrackState::reaches`.
test("declared skips up to the end settle the track", async () => {
	const producer = new TrackProducer("test", {});
	producer.accept({});
	const reader = producer.subscribe(withMax({ delay: { max: null }, order: "ascending" }));
	hooks.createEmpty(producer, 0n).finish();
	// Group 0's finish settles first, so only the skip can reach the end.
	await yieldNow();
	producer.finishAt({ group: 3n, frame: 0 });
	expect(producer.closed.peek()).toBeUndefined();
	const requests = producer.requests();
	requests.skipGroups(1n, 3n);
	requests.close();
	expect(producer.closed.peek()).toBeNull();
	expect((await reader.recvGroup())?.start).toBe(0n);
	expect(await reader.recvGroup()).toBeUndefined();
	reader.close();
});

// A skip is final: creating at a sequence an append or skip skipped throws, and a later drop
// leaves it skipped, while a dropped sequence may be created again. A skip from a Requests
// handle leaves cached sequences alone and replaces every drop, final or stale. Mirrors Rust.
test("creating a skipped sequence throws Skipped", () => {
	const producer = new TrackProducer("test", {});
	producer.accept({});
	const requests = producer.requests();
	hooks.createEmpty(producer, 0n).finish();
	hooks.createEmpty(producer, 3n).finish();
	hooks.appendNext(producer).finish();
	expect(() => hooks.createEmpty(producer, 1n)).toThrow(Skipped);

	requests.skipGroups(5n, 7n);
	expect(() => hooks.createEmpty(producer, 6n)).toThrow(Skipped);
	expect(() => requests.createGroup(textFrame("six", Timestamp.unscaled(6n)))).toThrow(Skipped);
	// No skip below group 0.
	expect(() => requests.skipGroups(-1n, 1n)).toThrow(RangeError);
	// The next sequence, 5, was skipped too.
	expect(() => hooks.appendNext(producer)).toThrow(Skipped);
	// A later drop leaves a skipped sequence skipped.
	expect(hooks.dropTrackGroups(producer, 1n, 2n, { reason: "drop" })).toEqual([]);
	expect(() => hooks.createEmpty(producer, 1n)).toThrow(Skipped);
	// A dropped sequence may be created again.
	hooks.dropTrackGroups(producer, 9n, 10n, { reason: "drop" });
	hooks.createEmpty(producer, 9n).finish();
	requests.close();

	const other = new TrackProducer("test", {});
	other.accept({});
	const reader = other.subscribe(withMax({ delay: { max: null } }));
	hooks.createEmpty(other, 1n).finish();
	hooks.dropTrackGroups(other, 3n, 4n, { reason: "drop" });
	hooks.dropTrackGroups(other, 4n, 5n, staleHole(1000));
	const skipper = other.requests();
	skipper.skipGroups(0n, 5n);
	skipper.close();
	hooks.supersedeStale(other);
	const drops: unknown[] = [];
	for (let next = hooks.tryRecvGroup(reader, true); next.kind !== "idle"; next = hooks.tryRecvGroup(reader, true)) {
		if (next.kind === "drop") drops.push([next.start, next.end, next.reason === "skip"]);
	}
	expect(drops).toEqual([
		[0n, 1n, true],
		[2n, 5n, true],
	]);
});

// An append keeps a drop below it, whether given before or between appends: it skips only what no
// earlier verdict covers, and a drop is not final. Mirrors Rust `appending_keeps_a_drop_below_it`.
test("an append keeps a drop below it", () => {
	const producer = new TrackProducer("test", {});
	producer.accept({ maxAge: null });
	const reader = producer.subscribe(withMax({ delay: { max: null } }));
	const requests = producer.requests();
	hooks.createEmpty(producer, 0n).finish();
	hooks.createEmpty(producer, 4n).finish();
	requests.dropGroups(1n, 2n);
	hooks.appendNext(producer).finish();
	requests.dropGroups(6n, 8n);
	producer.appendGroup(textFrame("nine", Timestamp.unscaled(9n))).finish();
	const drops: unknown[] = [];
	for (let next = hooks.tryRecvGroup(reader, true); next.kind !== "idle"; next = hooks.tryRecvGroup(reader, true)) {
		if (next.kind === "drop") drops.push([next.start, next.end, next.reason === "skip"]);
	}
	expect(drops).toEqual([
		[1n, 2n, false],
		[2n, 4n, true],
		[6n, 8n, false],
		[8n, 9n, true],
	]);
	// A drop is not final.
	requests.createGroup(textFrame("six", Timestamp.unscaled(6n))).finish();
	requests.close();
});

// Skips are kept and reported as runs: a huge skip or append gap costs one run and one
// report, whatever its length. Mirrors Rust.
test("a huge skip costs one run", () => {
	const FAR = 1n << 61n;
	for (const append of [false, true]) {
		const producer = new TrackProducer("test", {});
		producer.accept({ maxAge: null });
		const reader = producer.subscribe(withMax({ delay: { max: null } }));
		hooks.createEmpty(producer, 0n).finish();
		if (append) {
			hooks.createEmpty(producer, FAR).finish();
			hooks.appendNext(producer).finish();
		} else {
			const requests = producer.requests();
			requests.skipGroups(1n, FAR);
			requests.close();
			hooks.createEmpty(producer, FAR).finish();
		}
		const got: unknown[] = [];
		for (
			let next = hooks.tryRecvGroup(reader, true);
			next.kind !== "idle";
			next = hooks.tryRecvGroup(reader, true)
		) {
			if (next.kind === "group") got.push(next.group.start);
			else if (next.kind === "drop") got.push([next.start, next.end, next.reason === "skip"]);
		}
		const groups = append ? [FAR + 1n, FAR, 0n] : [FAR, 0n];
		expect(got.filter((entry) => typeof entry === "bigint")).toEqual(groups);
		expect(got.filter((entry) => typeof entry !== "bigint")).toEqual([[1n, FAR, true]]);
	}
});

// Mirrors moq-net's `the_reserved_sequence_is_refused` and `a_group_at_the_reserved_sequence_is_refused`.
test("the reserved sequence is refused", () => {
	const reserved = (1n << 64n) - 1n;
	const producer = new TrackProducer("test", {});
	expect(() => hooks.createEmpty(producer, 1n << 64n)).toThrow(RangeError);
	expect(() => hooks.createEmpty(producer, reserved)).toThrow(RangeError);
	expect(() => hooks.receiveGroup(producer, { start: reserved, offset: 0 })).toThrow(RangeError);
	hooks.createEmpty(producer, reserved - 1n).finish();
	expect(() => hooks.appendNext(producer)).toThrow(RangeError);
	// A run's exclusive end may sit at the reserved sequence, never past it.
	const requests = producer.requests();
	requests.skipGroups(1n << 63n, reserved);
	expect(() => requests.skipGroups(0n, 1n << 64n)).toThrow(RangeError);
	requests.close();
});

// A group streamed in at its first frame starts at that frame's time, and a run the publisher
// gave up reaches a reader as a drop with its error.
test("a streamed first frame keys its group, and a dropped run reaches a reader", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI });
	const subscriber = producer.subscribe(
		withMax({ delay: { max: null }, ranges: [{ start: 0n }], order: "ascending" }),
	);
	// Created, not appended, so the keys below stay the publisher's to give up.
	const requests = producer.requests();
	const frame = requests.createFrame({ size: 2, timestamp: Timestamp.fromMillis(5) });
	frame.write(new Uint8Array([1]));
	frame.write(new Uint8Array([2]));
	const group = frame.finish();
	expect(group.start).toBe(5n);
	group.writeFrame(textFrame("next", Timestamp.fromMillis(6)));
	group.finish();
	requests.dropGroups(0n, 5n);
	requests.close();

	expect(hooks.tryRecvGroup(subscriber, true)).toMatchObject({ kind: "drop", start: 0n, end: 5n });
	const got = subscriber.tryRecvGroup();
	expect(got?.start).toBe(5n);
	expect((await got?.readFrame())?.payload).toEqual(new Uint8Array([1, 2]));
	expect(dec.decode((await got?.readFrame())?.payload)).toBe("next");
});

// Mirrors the Rust `track::Finished` doctests: the handle `finish` returns takes no new
// writes, at compile time and at run time, yet still fills a late group below the end.
test("finishing returns handles that write nothing new but fill a late group", async () => {
	const producer = hooks.pendingTrack("test");
	const subscriber = producer.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 0n }] }));
	// Held, so the key below group 1 stays the publisher's to create.
	const requests = producer.requests();
	requests.createGroup(textFrame("one", Timestamp.unscaled(1n))).finish();
	const finished = producer.finish();
	// @ts-expect-error a finished track appends no group
	expect(() => finished.appendGroup(textFrame("two", Timestamp.unscaled(2n)))).toThrow("at or past the track's end");
	expect(() => requests.createGroup(textFrame("two", Timestamp.unscaled(2n)))).toThrow("at or past the track's end");

	const group = requests.createGroup(textFrame("late", Timestamp.unscaled(0n))).finish();
	requests.close();
	// @ts-expect-error a finished group takes no frame
	expect(() => group.writeFrame(textFrame("later", Timestamp.unscaled(group.start)))).toThrow();
	const reader = group.consume();
	expect(dec.decode((await reader.readFrame())?.payload)).toBe("late");
	expect(await reader.readFrame()).toBeUndefined();
	expect(await group.closed).toBeNull();

	const got: bigint[] = [];
	for (let next = subscriber.tryRecvGroup(); next; next = subscriber.tryRecvGroup()) got.push(next.start);
	expect(got.sort()).toEqual([0n, 1n]);
	expect(hooks.tryRecvGroup(subscriber, false)).toEqual({ kind: "done" });
	finished.close();
});

// A wider budget places its join on the groups a copy holds, judged against the reader's cap rather
// than the newest group, and nowhere of its own on a copy whose upstream says where its groups are: the groups
// owed there may not have arrived yet. Mirrors the Rust
// `a_fresh_start_judges_within_the_cap_and_defers_to_an_answering_upstream`.
test("track: a fresh start judges within the cap and defers to an answering upstream", () => {
	const producer = new TrackProducer("test", { maxAge: null, timescale: Timescale.MILLI });
	try {
		for (let key = 0n; key < 1000n; key += 20n) putGroup(producer, key, Number(key));
		const reader = producer.subscribe();
		expect(hooks.freshStart(reader, 0n, 200, undefined)).toBe(780n);
		expect(hooks.freshStart(reader, 0n, 200, 500n)).toBe(280n);
		hooks.awaitEdge(producer);
		expect(hooks.freshStart(reader, 0n, 200, undefined)).toBe(0n);
	} finally {
		producer.close();
	}
});

test("individual reads skip empty groups when seeking a timestamp", () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("test", { maxAge: null, timescale: Timescale.MILLI });
	const minimum = hooks.groupMinimum;
	const reader = producer.subscribe({ ranges: [{ start: 0n, order: "ascending" }] });
	try {
		const empty = 256n;
		for (let key = 0n; key < empty; key++) putGroup(producer, key);
		putGroup(producer, empty, Number(empty));
		let emptyReads = 0;
		hooks.groupMinimum = (group) => {
			if (group.start < empty) emptyReads++;
			return minimum(group);
		};
		for (let key = 0n; key < empty; key++) {
			const group = reader.tryRecvGroup();
			expect(group?.start).toBe(key);
			group?.close();
		}
		expect(emptyReads).toBe(0);
	} finally {
		hooks.groupMinimum = minimum;
		reader.close();
		producer.close();
		clock.installed.close();
	}
});

// A join past a run of empty groups finds the stamped group above them once, not once a key, so a
// publisher sending empty groups costs a join linear work. Mirrors the Rust `track_empty_join` bench.
test("track: a join past a run of empty groups searches it once", () => {
	const clock = manualTime(10_000);
	const producer = new TrackProducer("test", { maxAge: null, timescale: Timescale.MILLI });
	const minimum = hooks.groupMinimum;
	try {
		const empty = 1000n;
		putGroup(producer, 0n, 0);
		for (let key = 1n; key <= empty; key++) putGroup(producer, key);
		const edge = hooks.createEmpty(producer, empty + 1n);
		edge.writeFrame(textFrame("x", Timestamp.fromMillis(1000)));
		edge.writeFrame(textFrame("edge", Timestamp.fromMillis(3000)));
		const reader = producer.subscribe();
		let reads = 0;
		hooks.groupMinimum = (group) => {
			reads++;
			return minimum(group);
		};
		// The edge bounds every group below it at 2 s behind, past the budget.
		expect(hooks.joinStart(reader, 0n, 1000)).toBe(empty + 1n);
		expect(hooks.freshStart(reader, 0n, 1000, undefined)).toBe(empty + 1n);
		// A search per key reads about half a million.
		expect(reads).toBeLessThan(Number(empty) * 8);
		reader.close();
		edge.finish();
	} finally {
		hooks.groupMinimum = minimum;
		producer.close();
		clock.installed.close();
	}
});

// A join already placed, as a route switch asks a new copy for one, settles nothing for a live join
// beside it still waiting on its upstream's answer: where delivery starts waits on that answer, since
// a publisher starting before it names no start for the join, for good. Mirrors the Rust
// `a_placed_join_waits_on_an_unanswered_one_to_start`.
test("track: a placed join waits on an unanswered one to start", () => {
	const producer = receivedTrack({ timescale: Timescale.MILLI });
	hooks.awaitEdge(producer);
	const join: Range = { start: { live: { min: null, max: Duration.secs(1) } } };
	try {
		putGroup(producer, 0n, 0);
		const reader = producer.subscribe({ ranges: [join, join], placed: new Map([[1, 0n]]) });
		const starts = () => hooks.servingResolved(reader).map((range) => range?.start);
		expect(starts()).toEqual([undefined, 0n]);
		expect(hooks.sourceStart(reader)).toBe("pending");

		hooks.reportOldest(producer, { group: 0n });
		expect(hooks.sourceStart(reader)).not.toBe("pending");
		expect(starts()).toEqual([0n, 0n]);
	} finally {
		producer.close();
	}
});

// A lite-07 copy's upstream answers one live range with the oldest group its max age leaves, which
// places every join, a later one at once and without asking anything more. Mirrors the Rust
// `one_answer_places_every_live_join_of_a_received_copy`.
test("track: one answer places every live join of a received copy", () => {
	const producer = receivedTrack({ timescale: Timescale.MILLI });
	hooks.awaitEdge(producer);
	const join = (max: Duration | null): Subscription => ({ ranges: [{ start: { live: { min: null, max } } }] });
	const placed = (reader: Subscriber) => hooks.servingResolved(reader)[0]?.start;
	try {
		putGroup(producer, 9n, 9);
		// The group held would place both, but only upstream knows whether it holds older ones.
		const narrow = producer.subscribe(join(Duration.millis(3)));
		const wide = producer.subscribe(join(null));
		expect([placed(narrow), placed(wide)]).toEqual([undefined, undefined]);
		expect(drainGroups(wide)).toEqual([]);
		// One range asks for both.
		const asked = producer.subscription.peek();
		expect(asked?.ranges).toEqual(join(null).ranges);

		hooks.reportOldest(producer, { group: 4n });
		hooks.answerEdge(producer);
		putGroup(producer, 5n, 5);
		putGroup(producer, 4n, 4);
		expect([placed(narrow), placed(wide)]).toEqual([4n, 4n]);
		// Group 4 is past its max age.
		expect(drainGroups(narrow)).toEqual([9n, 5n]);
		expect(drainGroups(wide)).toEqual([9n, 5n, 4n]);

		const later = producer.subscribe(join(Duration.millis(7)));
		expect(placed(later)).toBe(4n);
		expect(drainGroups(later)).toEqual([9n, 5n, 4n]);
		expect(producer.subscription.peek()).toEqual(asked);

		// With no range reaching back live, nothing says it any more.
		for (const reader of [narrow, wide, later]) reader.close();
		hooks.reportOldest(producer, undefined);
		expect(placed(producer.subscribe(join(null)))).toBeUndefined();
	} finally {
		producer.close();
	}
});

// A subscriber hears the publisher's answer: at once on a local track, else once the upstream says where
// the live edge is, though the track holds no group for `largest` to report. Mirrors the Rust
// `answered_reports_an_empty_track`.
test("track: answered reports an empty track", async () => {
	const clock = manual();
	const local = new TrackProducer("test", { timescale: Timescale.MILLI });
	expect(await local.subscribe().answered()).toBeUndefined();
	local.close();

	const copy = receivedTrack({ timescale: Timescale.MILLI });
	hooks.awaitEdge(copy);
	const reader = copy.subscribe().ordered();
	try {
		const answer = reader.answered();
		expect(await settlesWithin(answer, clock)).toBe(false);
		hooks.answerEdge(copy);
		expect(await answer).toBeUndefined();

		// Asked again, it names the largest by then, whatever `largest` reported.
		hooks.reportedLargest(copy, { group: 4n, frame: 2 }, false);
		expect(await reader.largest()).toEqual({ group: 4n, frame: 2 });
		expect(await reader.answered()).toEqual({ group: 4n, frame: 2 });
	} finally {
		copy.close();
	}
});

// Mirrors the Rust `an_unanswered_track_ends_or_fails`.
test("track: an unanswered track ends or fails", async () => {
	const unanswered = () => {
		const copy = receivedTrack({ timescale: Timescale.MILLI });
		hooks.awaitEdge(copy);
		return { copy, reader: copy.subscribe() };
	};
	const ended = unanswered();
	const end = ended.reader.answered();
	ended.copy.finish();
	expect(await end).toBeUndefined();
	ended.copy.close();

	const failed = unanswered();
	const failure = failed.reader.answered();
	hooks.abortTrack(failed.copy, new StreamError(StreamCode.NotSupported));
	await expect(failure).rejects.toBeInstanceOf(StreamError);
});

// A copy fed the latest group alone says nothing of the ones below it, so a join there starts at once
// while one reaching back waits. Mirrors the Rust
// `a_join_at_the_latest_group_needs_no_answer_about_older_ones`.
test("track: a join at the latest group needs no answer about older ones", () => {
	const producer = receivedTrack({ timescale: Timescale.MILLI });
	hooks.awaitEdge(producer);
	try {
		const latest = producer.subscribe(LATEST);
		putGroup(producer, 9n, 9);
		// Group 9 may not be the latest.
		expect(drainGroups(latest)).toEqual([]);
		hooks.answerEdge(producer);
		hooks.reportLatest(producer, {});
		expect(drainGroups(latest)).toEqual([9n]);
		const back = producer.subscribe({ ranges: [{ start: { live: { min: null, max: Duration.secs(1) } } }] });
		expect(drainGroups(back)).toEqual([]);
		hooks.reportOldest(producer, { group: 9n });
		expect(drainGroups(back)).toEqual([9n]);
	} finally {
		producer.close();
	}
});

// A copy fed bounded history alone stops hearing of the groups published since, so a join waits for an
// answer of its own, unless one answered already reaches as far as the join does. Mirrors the Rust
// `a_join_waits_for_the_live_edge_once_no_answered_range_follows_it`.
test("track: a join waits for the live edge once no answered range follows it", () => {
	const producer = receivedTrack({ timescale: Timescale.MILLI });
	hooks.awaitEdge(producer);
	const join = (end?: bigint) =>
		producer.subscribe({ ranges: [end === undefined ? LATEST_RANGE : { ...LATEST_RANGE, end }] });
	try {
		putGroup(producer, 5n, 5);
		hooks.answerEdge(producer);
		hooks.reportLatest(producer, {});
		expect(drainGroups(join())).toEqual([5n]);

		hooks.reportLatest(producer, undefined);
		const waiting = join();
		// Group 5 may be long superseded.
		expect(drainGroups(waiting)).toEqual([]);
		hooks.reportLatest(producer, { through: 7n });
		expect(drainGroups(join(7n))).toEqual([5n]);
		// It reaches past the answer.
		expect(drainGroups(waiting)).toEqual([]);
		putGroup(producer, 9n, 9);
		hooks.reportLatest(producer, {});
		expect(drainGroups(waiting)).toEqual([9n]);
	} finally {
		producer.close();
	}
});

// An answer to a range that ends covers a join that ends by then, and leaves any other waiting: the
// groups past it are not in the span asked.
test("track: a bounded answer places only the joins it covers", () => {
	const producer = receivedTrack({ timescale: Timescale.MILLI });
	hooks.awaitEdge(producer);
	const join = (end?: bigint): Subscription => ({
		ranges: [{ start: { live: { min: null, max: null } }, ...(end === undefined ? {} : { end }) }],
	});
	try {
		putGroup(producer, 7n, 7);
		const [within, past, open] = [8n, 10n, undefined].map((end) => producer.subscribe(join(end)));
		hooks.reportOldest(producer, { group: 7n, through: 9n });
		const starts = [within, past, open].map((reader) => hooks.servingResolved(reader)[0]?.start);
		expect(starts).toEqual([7n, undefined, undefined]);
	} finally {
		producer.close();
	}
});

// A copy whose wire carries no live join (lite-06, moq-transport) reaches back over the groups it
// holds, waiting on nothing upstream.
test("track: a copy that awaits no answer places a join on what it holds", () => {
	const producer = receivedTrack({ timescale: Timescale.MILLI });
	try {
		for (const key of [1000n, 1500n, 1900n]) putGroup(producer, key, Number(key));
		const reader = producer.subscribe({
			ranges: [{ start: { live: { min: null, max: Duration.millis(300) } } }],
		});
		expect(drainGroups(reader)).toEqual([1900n, 1500n]);
	} finally {
		producer.close();
	}
});

// A declared end may arrive before the groups below it, so a live join no answer placed waits on.
// Once the end settles it reaches back over what is held, rather than waiting forever on an answer
// that won't come. Mirrors the Rust `a_settled_end_resolves_an_unanswered_live_join`.
test("track: a declared end resolves an unanswered live join", () => {
	const producer = receivedTrack({ timescale: Timescale.MILLI });
	hooks.awaitEdge(producer);
	try {
		putGroup(producer, 1000n, 1000);
		putGroup(producer, 3000n, 3000);
		hooks.endTrack(producer, { group: 3001n, frame: 0 });
		const reader = producer.subscribe({ ranges: [{ start: { live: { min: null, max: null } } }] });
		// The groups below the end are still owed.
		expect(drainGroups(reader)).toEqual([]);
		hooks.settleTail(producer);
		expect(drainGroups(reader)).toEqual([3000n, 1000n]);
	} finally {
		producer.close();
	}
});

// A received lite-07 copy's live joins stay where its upstream's answer placed them once the end is
// declared, though a group below that end is still owed. Mirrors the Rust
// `a_received_copy_keeps_a_join_answer_past_its_declared_end`.
test("track: a received copy keeps a join answer past its declared end", () => {
	const producer = receivedTrack({ timescale: Timescale.MILLI });
	hooks.awaitEdge(producer);
	try {
		const reader = producer.subscribe({ ranges: [{ start: { live: { min: null, max: Duration.secs(3) } } }] });
		hooks.reportOldest(producer, { group: 4000n });
		// An end past the groups held, still owed the ones between.
		hooks.endTrack(producer, { group: 7001n, frame: 0 });
		putGroup(producer, 4000n, 4000);
		putGroup(producer, 6000n, 6000);
		expect(hooks.servingResolved(reader)[0]?.start).toBe(4000n);
		expect(drainGroups(reader)).toEqual([6000n, 4000n]);
	} finally {
		producer.close();
	}
});

// A lite-07 copy holding a whole burst for a live join still waiting on its upstream, whose
// publisher declares the end before answering the join, as the draft lets it: the read is neither
// over at that end nor placed from the cache, the answer places it, and the copy ends only once its
// session settles the tail. Mirrors the Rust `an_arrival_read_takes_a_join_answered_after_the_end`
// and `an_ordered_read_takes_a_join_answered_after_the_end`.
test("track: a read takes a join answered after the end", async () => {
	for (const ordered of [false, true]) {
		const producer = receivedTrack({ timescale: Timescale.MILLI, maxAge: Duration.millis(30_000) });
		hooks.proveTrack(producer);
		hooks.awaitEdge(producer);
		const join: Subscription = {
			ranges: [{ start: { live: { min: null, max: null } }, order: ordered ? "ascending" : "descending" }],
		};
		try {
			const sub = producer.subscribe(join);
			const seq = ordered ? sub.ordered() : undefined;
			const read = () => (seq ? seq.tryNextGroup() : sub.tryRecvGroup());
			for (const key of [10n, 11n, 12n]) putGroup(producer, key, Number(key));
			hooks.skipTrackGroups(producer, 0n, 10n);
			// SUBSCRIBE_END, as its session declares it: the tail is still pending.
			hooks.endTrack(producer, { group: 13n, frame: 0 });
			expect(read()).toBeUndefined();
			hooks.reportOldest(producer, { group: 10n });
			hooks.settleTail(producer);
			const keys: bigint[] = [];
			for (let group = read(); group; group = read()) keys.push(group.start);
			expect(keys).toEqual(ordered ? [10n, 11n, 12n] : [12n, 11n, 10n]);
			expect(await (seq ? seq.nextGroup() : sub.recvGroup())).toBeUndefined();
		} finally {
			producer.close();
		}
	}
});

// A bounded live join whose upstream's oldest group is past its end delivers nothing, whether the end
// is declared or not, rather than wait on groups. Mirrors the Rust
// `a_bounded_join_answered_empty_delivers_nothing`.
test("track: a bounded join answered empty delivers nothing past a declared end", () => {
	for (const ended of [false, true]) {
		const producer = receivedTrack({ timescale: Timescale.MILLI });
		hooks.awaitEdge(producer);
		try {
			const reader = producer.subscribe({
				ranges: [{ start: { live: { min: null, max: Duration.secs(1) } }, end: 500n }],
			});
			expect(hooks.servingResolved(reader)).toEqual([undefined]);
			hooks.reportOldest(producer, { group: 501n });
			// An end past the groups held, still owed the ones between.
			if (ended) hooks.endTrack(producer, { group: 7001n, frame: 0 });
			putGroup(producer, 1000n, 1000);
			expect(hooks.servingResolved(reader)).toEqual([{ start: 501n, end: 501n, floored: true }]);
			expect(hooks.sourceStart(reader)).not.toBe("pending");
			expect(reader.tryRecvGroup()).toBeUndefined();
		} finally {
			producer.close();
		}
	}
});

// A copy whose keys past a group are given up places a time start inside that group once a later
// frame passes the time or the group ends, which changes only the group: an arrival read and an
// ordered read parked on it wake then and take the group. Mirrors the Rust
// `a_frame_or_end_placing_a_time_start_wakes_its_reads`.
test("track: a frame or end placing a time start wakes its reads", async () => {
	for (const place of ["frame", "open", "finish", "finishAt"] as const) {
		const producer = receivedTrack({
			timescale: Timescale.MILLI,
			compression: place === "open" ? "deflate" : undefined,
		});
		try {
			const group = hooks.createEmpty(producer, 1000n);
			group.writeFrame(textFrame("x", Timestamp.fromMillis(1000)));
			hooks.skipTrackGroups(producer, 1001n, 2000n);
			const from = () => withMax({ delay: { max: null }, ranges: [{ start: 1500n }] });
			const arrival = producer.subscribe(from());
			const ordered = producer.subscribe(from()).ordered();
			let orderedTook: bigint | undefined;
			// The read left parked fails once the track closes unfinished.
			const read = ordered.nextGroup().then((taken) => {
				orderedTook = taken?.start;
			});
			await yieldNow();
			expect(arrival.tryRecvGroup()).toBeUndefined();
			let woke = false;
			const dispose = hooks.groupChanged(arrival, () => {
				woke = true;
			});
			// Ending before the time leaves it in the skipped keys past the group, which reads none.
			const open =
				place === "open" ? group.createFrame({ size: 0, timestamp: Timestamp.fromMillis(1600) }) : undefined;
			if (place === "frame") group.writeFrame(textFrame("x", Timestamp.fromMillis(1600)));
			else if (place === "finish") group.finish();
			else if (place === "finishAt") group.finishAt(1001n);
			await yieldNow();
			dispose();
			const taken = place === "finishAt" ? undefined : 1000n;
			expect([place, woke]).toEqual([place, true]);
			expect([place, arrival.tryRecvGroup()?.start]).toEqual([place, taken]);
			expect([place, orderedTook]).toEqual([place, taken]);
			open?.finish().finish();
			producer.close();
			await read.catch(() => undefined);
		} finally {
			producer.close();
		}
	}
});

// Mirrors moq-net's `unplaced_holds_only_what_containing_cant_place`: a run holds only times
// `containing` can't place, but those a reported start places directly, and a time it leaves out
// lies between two held groups, which the window tries each time.
test("track: a reader's unplaced times are only times its holdings can't place", () => {
	let seed = 5;
	const random = (below: number) => {
		seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
		// The high bits: an LCG's low bits cycle.
		return (seed >>> 16) % below;
	};
	for (let round = 0; round < 400; round++) {
		const received = random(2) === 0;
		const producer = received ? receivedTrack() : new TrackProducer("test", { maxAge: null });
		const starts: [bigint, bigint | undefined][] = [];
		if (received) {
			for (let n = random(3); n > 0; n--) {
				const start = random(3) === 0 ? undefined : BigInt(random(48));
				starts.push([BigInt(random(48)), start]);
			}
			hooks.timeStarts(producer, starts);
		}
		// Every reported start places its time, whatever the budget.
		const reported = new Set(starts.map(([time]) => time));
		const reader = producer.subscribe();
		for (let step = random(16); step >= 0; step--) {
			const holdings = hooks.subscriberHoldings(reader);
			const unplaced = holdings.unplaced?.();
			expect(unplaced).toBeDefined();
			const first = holdings.nextStart(0n);
			for (let at = 0n; at < 64n; at++) {
				const open = unplaced?.runs.some((run) => run.start <= at && at < run.end) ?? false;
				const unknown = holdings.containing(at, NO_MAX_DELAY) === "unknown";
				const between = first !== undefined && first < at && holdings.nextStart(at + 1n) !== undefined;
				if (reported.has(at)) expect([at, unknown]).toEqual([at, false]);
				else if (open) expect([at, unknown]).toEqual([at, true]);
				else if (unknown) expect([at, received && between]).toEqual([at, true]);
			}
			const key = BigInt(random(48));
			const op = random(3);
			if (op < 2) {
				try {
					// Finished, or left open: an open group places no time past its newest frame.
					if (op === 0) putGroup(producer, key);
					else hooks.createEmpty(producer, key);
				} catch {
					// A key this copy refuses, such as one a skip covers.
				}
			} else hooks.dropTrackGroups(producer, key, key + BigInt(1 + random(4)), { reason: "drop" });
		}
		producer.close();
	}
});

// The aggregate as it was folded from every subscriber before it was counted, kept to check the
// counted one against: Rust's Subscription::poll_combined.
function foldSubscriptions(subscriptions: Iterable<Subscription | undefined>): Subscription | undefined {
	let combined: Subscription | undefined;
	for (const subscription of subscriptions) {
		if (!subscription) continue;
		if (!combined) {
			combined = { ...subscription };
			continue;
		}
		combined.ranges = [...(combined.ranges ?? []), ...(subscription.ranges ?? [])];
	}
	if (!combined) return undefined;
	combined.ranges = union(combined.ranges ?? []);
	return combined;
}

// Joins, whole replacements, edits by key, closes, and fetches each move the counted aggregates
// to exactly what folding every subscriber gives.
test("the counted aggregates match a full fold of every subscriber", async () => {
	let seed = 7;
	const random = (below: number) => {
		seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
		// The high bits: an LCG's low bits cycle.
		return (seed >>> 16) % below;
	};
	const anchor = (): bigint | undefined => (random(6) < 2 ? undefined : BigInt(random(24)));
	const range = (): Range => {
		const out: Range = {};
		const max = random(5) === 0 ? null : Duration.millis(random(4) * 100);
		const start = random(5) === 0 ? { live: { min: null, max } } : anchor();
		if (start !== undefined) out.start = start;
		const end = random(3) === 0 ? undefined : anchor();
		if (end !== undefined) out.end = end;
		// Each range at its own policy, the defaults left out as the model holds them.
		const priority = random(4);
		if (priority !== 0) out.priority = priority;
		if (random(2) === 0) out.order = "ascending";
		return out;
	};
	type Held = {
		subscriber: ReturnType<TrackProducer["subscribe"]>;
		keys: Map<bigint, Range>;
		next: bigint;
		fetch: boolean;
	};
	for (let round = 0; round < 50; round++) {
		const producer = new TrackProducer("test", {});
		const held: Held[] = [];
		for (let step = 0; step < 60; step++) {
			const op = held.length === 0 ? 0 : random(8);
			const pick = held[random(held.length)];
			if (op === 0 && held.length < 6) {
				const ranges = Array.from({ length: random(6) }, range);
				const subscriber = producer.subscribe({ ranges });
				held.push({
					subscriber,
					keys: new Map(ranges.map((r, i) => [BigInt(i), r])),
					next: BigInt(ranges.length),
					fetch: false,
				});
			} else if (op === 1 && !pick.fetch) {
				const ranges = Array.from({ length: random(6) }, range);
				const before = [...pick.keys.values()];
				pick.subscriber.update({ ranges });
				// A whole replacement rekeys by position only when the ranges change.
				if (!Bun.deepEquals(before, ranges)) {
					pick.keys = new Map(ranges.map((r, i) => [BigInt(i), r]));
					if (pick.next < BigInt(ranges.length)) pick.next = BigInt(ranges.length);
				}
			} else if (op <= 4 && !pick.fetch) {
				const retire: bigint[] = [];
				const add: [bigint, Range][] = [];
				for (const key of pick.keys.keys()) if (random(3) === 0) retire.push(key);
				for (const key of pick.keys.keys()) if (random(5) === 0) add.push([key, range()]);
				for (let count = random(3); count > 0; count--) add.push([pick.next++, range()]);
				const readded = new Set(add.map(([key]) => key));
				for (const key of retire) if (!readded.has(key)) pick.keys.delete(key);
				for (const [key, r] of add) pick.keys.set(key, r);
				hooks.editSubscriber(pick.subscriber, { retire, add });
			} else if (op === 5 && !pick.fetch) {
				hooks.asFetch(pick.subscriber);
				pick.fetch = true;
			} else if (op >= 6) {
				pick.subscriber.close();
				held.splice(held.indexOf(pick), 1);
				// The close signal removes this subscriber from both aggregates.
				await pick.subscriber.closed;
			}
			for (const { subscriber, keys } of held)
				expect(subscriber.subscription.peek()?.ranges).toEqual([...keys.values()]);
			const all = held.map(({ subscriber }) => subscriber.subscription.peek());
			const live = held.filter(({ fetch }) => !fetch).map(({ subscriber }) => subscriber.subscription.peek());
			expect(hooks.requested(producer).peek()).toEqual(foldSubscriptions(all));
			expect(producer.subscription.peek()).toEqual(foldSubscriptions(live));
		}
		producer.close();
	}
});

test("recovery waits for a successor's first frame", () => {
	manualTime(0);
	const producer = receivedTrack({ timescale: Timescale.MILLI });
	const requests = producer.requests();
	const reader = producer.subscribe(within(1));
	try {
		putGroup(producer, 3n, 3);
		expect(drainGroups(reader)).toEqual([3n]);
		const next = hooks.createEmpty(producer, 2n);
		expect(drainGroups(reader)).toEqual([2n]);
		putGroup(producer, 1n, 1);
		expect(drainGroups(reader)).toEqual([]);
		next.writeFrame(textFrame("x", Timestamp.fromMillis(2)));
		next.finish();
		expect(drainGroups(reader)).toEqual([]);
		reader.update(within(10));
		expect(drainGroups(reader)).toEqual([1n]);
	} finally {
		reader.close();
		requests.close();
		producer.close();
	}
});

// On a time-keyed track a group's key proves its start, so one landing again below a newer group still
// bounds the group below it, whether the live feed or a fill brings it. Mirrors the Rust
// `a_refetched_group_at_its_key_bounds_the_one_below`.
test("a refetched group at its key bounds the one below", async () => {
	for (const sequenced of [false, true]) {
		for (const filled of [false, true]) {
			const label = `sequenced=${sequenced}, filled=${filled}`;
			manualTime(0);
			const producer = receivedTrack({ timescale: Timescale.MILLI });
			if (sequenced) hooks.startsAtKeys(producer);
			const requests = producer.requests();
			const judge = producer.subscribe(within(100_000));
			const history = producer.subscribe({ ranges: [{ start: 10_000n, end: 10_000n }] });
			const old = () => [0n, 10_000n, 20_000n].map((key) => !!hooks.staleAt(judge, key).expired());
			try {
				putGroup(producer, 0n, 0);
				const lost = [10_000, 20_000].map((ms) => {
					const group = hooks.createEmpty(producer, BigInt(ms));
					group.writeFrame(textFrame("x", Timestamp.fromMillis(ms)));
					return group;
				});
				for (const ms of [1_000_000, 1_020_000]) putGroup(producer, BigInt(ms), ms);
				expect(old(), `${label}: before`).toEqual([true, true, false]);
				for (const group of lost) hooks.abortGroup(group, new StreamError(StreamCode.Cancel));
				expect(old(), `${label}: lost`).toEqual([false, false, false]);
				if (filled) {
					expect(history.tryRecvGroup()).toBeUndefined();
					const fill = defined(await requests.requestedFill());
					const group = defined(fill.accept(10_000n));
					group.writeFrame(textFrame("x", Timestamp.fromMillis(10_000)));
					group.finish();
					fill.close();
				} else {
					putGroup(producer, 10_000n, 10_000);
				}
				// A sequence number proves nothing, so there the reach runs on to 1000000.
				expect(old()[0], `${label}: refetched`).toBe(!sequenced);
			} finally {
				judge.close();
				history.close();
				requests.close();
				producer.close();
			}
		}
	}
});

// A cold lite-07 copy whose upstream starts it at group 0.
function coldCopy() {
	const producer = receivedTrack({ timescale: Timescale.MILLI });
	hooks.proveTrack(producer);
	hooks.startTrack(producer, { start: 0n, resolved: true });
	return producer;
}

// The largest group upstream reported convicts a group by its own end before anything lands above it,
// waking a reader that already holds it. Mirrors the Rust `a_reported_largest_expires_a_held_group`.
test("a reported largest expires a held group", async () => {
	const clock = manualTime(0);
	const producer = coldCopy();
	const reader = producer.subscribe(within(1500));
	try {
		const open = hooks.createEmpty(producer, 0n);
		open.writeFrame(textFrame("x", Timestamp.fromMillis(0)));
		const held = defined(reader.tryRecvGroup());
		const expired = race([new Promise<void>(() => {}), held.expired]);
		open.finishAt(1000n);
		await clock.advanceTo(0);
		expect(held.expired.peek()).toBeUndefined();
		hooks.reportedLargest(producer, { group: 4000n, frame: 0 }, false);
		expect(await expired).toMatchObject({ code: StreamCode.Old });
	} finally {
		reader.close();
		producer.close();
	}
});

// A group's end landing after the report expires it the same, waking a reader that waits on nothing else.
// Mirrors the Rust `an_end_expires_a_held_group_behind_a_reported_largest`.
test("an end expires a held group behind a reported largest", async () => {
	const clock = manualTime(0);
	const producer = coldCopy();
	const reader = producer.subscribe(within(1500));
	try {
		hooks.reportedLargest(producer, { group: 4000n, frame: 0 }, false);
		const open = hooks.createEmpty(producer, 0n);
		open.writeFrame(textFrame("x", Timestamp.fromMillis(0)));
		const held = defined(reader.tryRecvGroup());
		const expired = race([new Promise<void>(() => {}), held.expired]);
		await clock.advanceTo(0);
		expect(held.expired.peek()).toBeUndefined();
		open.finishAt(1000n);
		expect(await expired).toMatchObject({ code: StreamCode.Old });
	} finally {
		reader.close();
		producer.close();
	}
});

test("an open copy's end bounds its reach in the same turn", () => {
	manualTime(0);
	const producer = receivedTrack({ timescale: Timescale.MILLI, maxAge: Duration.millis(1500) });
	const reader = producer.subscribe(withMax({ order: "ascending", delay: { max: Duration.millis(1500) } }));
	try {
		const open = hooks.createEmpty(producer, 0n);
		open.writeFrame(textFrame("x", Timestamp.fromMillis(0)));
		open.finishAt(1000n);
		putGroup(producer, 4000n, 4000);
		expect(drainGroups(reader)).toEqual([4000n]);
	} finally {
		reader.close();
		producer.close();
	}
});

// A reported largest judges nothing where keys say nothing of time or once skipped, and never proves a
// group fresh. A range that ends before it is judged by it all the same. Mirrors the Rust
// `a_reported_largest_judges_only_by_time_within_the_window`.
test("a reported largest judges only by time within the window", () => {
	manualTime(0);
	const old = (producer: TrackProducer, max: number, end?: bigint) => {
		const reader = producer.subscribe(withMax({ ranges: [{ end }], delay: { max: Duration.millis(max) } }));
		try {
			return !!hooks.staleAt(reader, 0n).expired();
		} finally {
			reader.close();
		}
	};
	const report = (producer: TrackProducer) => {
		const group = hooks.createEmpty(producer, 0n);
		group.writeFrame(textFrame("x", Timestamp.fromMillis(0)));
		group.finishAt(1000n);
		hooks.reportedLargest(producer, { group: 4000n, frame: 0 }, false);
	};
	const producer = coldCopy();
	const sequenced = coldCopy();
	hooks.startsAtKeys(sequenced);
	try {
		report(producer);
		expect(old(producer, 1500)).toBe(true);
		expect(old(producer, 1500, 3999n), "past the range's end").toBe(true);
		expect(old(producer, 4000), "within the budget").toBe(false);
		hooks.skipTrackGroups(producer, 4000n, 4001n);
		expect(old(producer, 1500), "skipped").toBe(false);
		report(sequenced);
		expect(old(sequenced, 1500), "sequence numbers").toBe(false);
	} finally {
		producer.close();
		sequenced.close();
	}
});

// A group that does not say where it ends is delivered at once while the edge is only reported: one
// slightly past the budget beats a wait. What already proves it stale still gives it up. Mirrors the
// Rust `an_unended_group_waits_on_no_reported_edge`.
test("an unended group waits on no reported edge", async () => {
	manualTime(0);
	const opened = (budget: number) => {
		const producer = coldCopy();
		const reader = producer.subscribe(withMax({ order: "ascending", delay: { max: Duration.millis(budget) } }));
		hooks.reportedLargest(producer, { group: 10_000n, frame: 0 }, false);
		putGroup(producer, 0n, 0);
		return { producer, reader };
	};

	// Under a budget shorter than the subscription's grace too.
	for (const budget of [500, 5000]) {
		for (const ordered of [false, true]) {
			const { producer, reader } = opened(budget);
			const group = await (ordered ? reader.ordered().nextGroup() : reader.recvGroup());
			expect(group?.start, `budget=${budget}, ordered=${ordered}`).toBe(0n);
			reader.close();
			producer.close();
		}
	}

	// A closer successor already held proves it stale, and is delivered in its place.
	const { producer, reader } = opened(5000);
	putGroup(producer, 1000n, 1000);
	expect(drainGroups(reader)).toEqual([1000n]);
	putGroup(producer, 10_000n, 10_000);
	expect(drainGroups(reader)).toEqual([10_000n]);
	reader.close();
	producer.close();
});

// A live join on a copy with groups cached takes none of them until upstream answers where the live edge
// is, whose report then gives up the ones past the budget. Mirrors the Rust
// `cached_groups_wait_for_the_live_subscription`.
test("cached groups wait for the live subscription", () => {
	manualTime(0);
	const producer = coldCopy();
	hooks.awaitEdge(producer);
	for (const ms of [0, 1000, 9000]) putGroup(producer, BigInt(ms), ms);
	const reader = producer.subscribe(within(5000));
	expect(drainGroups(reader)).toEqual([]);
	hooks.reportOldest(producer, { group: 0n });
	hooks.answerEdge(producer);
	hooks.reportedLargest(producer, { group: 10_000n, frame: 0 }, false);
	// Group 1000 may reach 9000, but group 0 ended by 1000.
	expect(drainGroups(reader)).toEqual([9000n, 1000n]);
	reader.close();
	producer.close();
});

// A group below one held waits on the reader's own fill between them, as it does without a reported edge:
// whatever the fill brings may bound it sooner. Mirrors the Rust
// `a_fill_below_a_held_group_is_waited_on_behind_a_reported_edge`.
test("a fill below a held group is waited on behind a reported edge", async () => {
	manualTime(0);
	const producer = receivedTrack({ timescale: Timescale.MILLI });
	hooks.proveTrack(producer);
	const requests = producer.requests();
	const reader = producer.subscribe({ ranges: [{ start: 4000n }] });
	hooks.startTrack(producer, { start: 4000n, requested: 4000n, resolved: true });
	hooks.reportedLargest(producer, { group: 10_000n, frame: 0 }, false);
	putGroup(producer, 4000n, 4000);
	expect(drainGroups(reader)).toEqual([4000n]);
	reader.update(withMax({ order: "ascending", delay: { max: Duration.millis(7000) } }));
	expect(drainGroups(reader)).toEqual([]);
	const fill = defined(await requests.requestedFill());
	expect([fill.start, fill.end]).toEqual([0n, 4000n]);
	putGroup(producer, 0n, 0);
	expect(drainGroups(reader)).toEqual([]);
	putGroup(producer, 1000n, 1000);
	expect(drainGroups(reader)).toEqual([]);
	fill.close();
	expect(drainGroups(reader)).toEqual([1000n]);
	reader.close();
	requests.close();
	producer.close();
});

test.each(["buffered reset", "empty between", "two resets", "discarded header"])(
	"a recovered start bounds a lower group (%s)",
	async (kind) => {
		const clock = manualTime(0);
		const producer = receivedTrack({ timescale: Timescale.MILLI });
		hooks.proveTrack(producer);
		const requests = producer.requests();
		const reader = producer.subscribe({ ranges: [{ start: 4000n }] });
		try {
			hooks.startTrack(producer, { start: 4000n, requested: 4000n, resolved: true });
			putGroup(producer, 4000n, 4000);
			expect(drainGroups(reader)).toEqual([4000n]);
			reader.update(withMax({ order: "ascending", delay: { max: Duration.millis(1500) } }));
			expect(drainGroups(reader)).toEqual([]);
			const fill = defined(await requests.requestedFill());
			const upper = defined(fill.accept(1000n));
			if (kind === "empty between") defined(fill.accept(500n)).finish();
			const middle = kind === "two resets" ? defined(fill.accept(500n)) : undefined;
			if (kind === "discarded header") {
				fill.dropGroups(1001n, 4000n);
				const duplicate = defined(reader.tryRecvGroup());
				expect(duplicate.start).toBe(1000n);
				duplicate.close();
				await clock.advanceTo(0);
			}
			const lower = defined(fill.accept(0n));
			lower.writeFrame(textFrame("x", Timestamp.fromMillis(0)));
			lower.finish();
			fill.close();
			if (kind === "discarded header") {
				// Nothing but the first frame can wake this arrival-order read. The
				// reader has already released the mirror that received the header.
				putGroup(producer, 4001n, 4001);
				let received: bigint | undefined;
				const waiting = reader.recvGroup().then((group) => {
					received = group?.start;
					group?.close();
				});
				await clock.advanceTo(0);
				expect(received).toBeUndefined();
				upper.writeFrame(textFrame("x", Timestamp.fromMillis(1000)));
				await clock.advanceTo(0);
				expect(received).toBe(4001n);
				await waiting;
				return;
			}
			if (middle) hooks.abortGroup(middle, new Error("reset"));
			hooks.abortGroup(upper, new Error("reset"));
			expect(drainGroups(reader)).toEqual([]);
			if (middle) {
				const first = defined(await requests.requestedFill());
				expect([first.start, first.end]).toEqual([500n, 501n]);
				first.dropGroups(500n, 501n);
				first.close();
				expect(drainGroups(reader)).toEqual([]);
			}
			const proof = defined(await requests.requestedFill());
			expect([proof.start, proof.end]).toEqual([1000n, 1001n]);
			const recovered = defined(proof.accept(1000n));
			recovered.writeFrame(textFrame("x", Timestamp.fromMillis(1000)));
			recovered.finish();
			proof.close();
			expect(drainGroups(reader)).toEqual([1000n]);
		} finally {
			reader.close();
			requests.close();
			producer.close();
		}
	},
);

// A fetched copy's start never displaces the live departure above it, so the group fetched again is still
// bounded by it. Mirrors the Rust `a_fetched_start_yields_to_a_live_departure_and_a_skip`.
test("a fetched start yields to a live departure", async () => {
	const clock = manualTime(0);
	const pool = new Pool({ expiry: Duration.millis(10_000) });
	const producer = receivedTrack({ timescale: Timescale.MILLI });
	hooks.poolTrack(producer, pool);
	const requests = producer.requests();
	const judge = producer.subscribe(within(500_000));
	try {
		// Lost by the live feed, so a fill is asked for it.
		hooks.abortGroup(hooks.createEmpty(producer, 10_000n), new StreamError(StreamCode.Cancel));
		putGroup(producer, 20_000n, 20_000);
		putGroup(producer, 1_000_000n, 1_000_000);
		for (const at of [40_000, 80_000]) {
			clock.set(at);
			pool.sweep();
			expect(keeps(producer, 10_000n), `at=${at}`).toBe(false);
			expect(keeps(producer, 20_000n), `at=${at}`).toBe(false);
			const history = producer.subscribe({ ranges: [{ start: 10_000n, end: 10_000n }] });
			expect(history.tryRecvGroup()).toBeUndefined();
			const fill = defined(await requests.requestedFill());
			const group = defined(fill.accept(10_000n));
			group.writeFrame(textFrame("x", Timestamp.fromMillis(10_000)));
			group.finish();
			fill.close();
			history.close();
			expect(!!hooks.staleAt(judge, 10_000n).expired(), `at=${at}`).toBe(true);
		}
	} finally {
		judge.close();
		requests.close();
		producer.close();
	}
});

// A group skipped after a fill served it was never produced, so its start bounds nothing. Mirrors the Rust
// `a_fetched_start_yields_to_a_live_departure_and_a_skip`.
test("a skipped fetched group bounds nothing below it", async () => {
	manualTime(0);
	const producer = receivedTrack({ timescale: Timescale.MILLI });
	const requests = producer.requests();
	const judge = producer.subscribe(within(500_000));
	const history = producer.subscribe({ ranges: [{ start: 10_000n, end: 10_000n }] });
	const old = () => !!hooks.staleAt(judge, 0n).expired();
	try {
		putGroup(producer, 0n, 0);
		// Lost by the live feed, so a fill is asked for it.
		hooks.abortGroup(hooks.createEmpty(producer, 10_000n), new StreamError(StreamCode.Cancel));
		putGroup(producer, 1_000_000n, 1_000_000);
		expect(history.tryRecvGroup()).toBeUndefined();
		const fill = defined(await requests.requestedFill());
		const group = defined(fill.accept(10_000n));
		group.writeFrame(textFrame("x", Timestamp.fromMillis(10_000)));
		expect(old()).toBe(true);
		group.skip();
		expect(old()).toBe(false);
		fill.close();
	} finally {
		judge.close();
		history.close();
		requests.close();
		producer.close();
	}
});

// A group refetched after its copy failed proves no start where keys are sequence numbers, so it never
// bounds the group below it: a read looks past it rather than waiting for a bound it never gives.
test("recovery waits on no bound from a refetched successor", () => {
	manualTime(0);
	const producer = receivedTrack({ timescale: Timescale.MILLI });
	hooks.startsAtKeys(producer);
	const requests = producer.requests();
	const reader = producer.subscribe(within(10));
	try {
		putGroup(producer, 3n, 3);
		const failed = hooks.createEmpty(producer, 2n);
		failed.writeFrame(textFrame("x", Timestamp.fromMillis(2)));
		hooks.abortGroup(failed, new StreamError(StreamCode.Cancel));
		expect(drainGroups(reader)).toEqual([3n]);
		const again = hooks.createEmpty(producer, 2n);
		again.writeFrame(textFrame("x", Timestamp.fromMillis(2)));
		putGroup(producer, 1n, 1);
		expect(drainGroups(reader)).toEqual([2n, 1n]);
	} finally {
		reader.close();
		requests.close();
		producer.close();
	}
});

test("a lite-07 fill refusal below the old start waits for the widened feed", async () => {
	const producer = receivedTrack({ timescale: Timescale.MILLI });
	hooks.proveTrack(producer);
	const requests = producer.requests();
	const reader = producer.subscribe({ ranges: [{ start: 3n }] });
	const arrive = (key: bigint) => {
		const group = hooks.receiveGroup(producer, { start: key, offset: 0 });
		group.writeFrame(textFrame("x", Timestamp.fromMillis(Number(key))));
		group.finish();
	};
	const read = (key: bigint) => {
		const next = hooks.tryRecvGroup(reader, true);
		if (next.kind !== "group") throw new Error(`expected group ${key}, got ${next.kind}`);
		expect(next.group.start).toBe(key);
		next.group.close();
	};
	try {
		hooks.startTrack(producer, { start: 3n, requested: 3n, feed: [{ start: 3n, end: 5n }] });
		arrive(3n);
		read(3n);
		reader.update({ ranges: [{}] });
		hooks.startTrack(producer, { start: 3n, resolved: true, feed: [{ start: 0n, end: 5n }] });
		expect(hooks.tryRecvGroup(reader, true)).toEqual({ kind: "idle" });
		const fill = await requests.requestedFill();
		if (!fill) throw new Error("expected a fill below the start");
		expect([fill.start, fill.end]).toEqual([0n, 3n]);

		// The fill range answered empty. Its answer can overtake the widened feed's groups.
		fill.refuseGroups(0n, 3n, new StreamError(StreamCode.NotFound));
		fill.close();
		expect(hooks.tryRecvGroup(reader, true)).toEqual({ kind: "idle" });
		hooks.startTrack(producer, { start: 0n, feed: [{ start: 0n, end: 5n }] });
		arrive(2n);
		read(2n);
		arrive(0n);
		read(0n);
		hooks.dropTrackGroups(producer, 1n, 2n, { reason: "drop" });
		expect(hooks.tryRecvGroup(reader, true)).toMatchObject({ kind: "drop", start: 1n, end: 2n, reason: "drop" });
		arrive(4n);
		read(4n);
	} finally {
		reader.close();
		requests.close();
		producer.close();
	}
});

test("a lite-07 fill refusal settles when the covering range answers empty", async () => {
	const producer = receivedTrack({ timescale: Timescale.MILLI });
	hooks.proveTrack(producer);
	const requests = producer.requests();
	const reader = producer.subscribe({ ranges: [{}] });
	try {
		// The first range already answered. A pending history range may deliver older keys.
		hooks.startTrack(producer, { start: 3n, resolved: true, feed: [{ start: 0n, end: 5n }] });
		putGroup(producer, 3n, 3);
		const group = await reader.recvGroup();
		expect(group?.start).toBe(3n);
		group?.close();
		expect(hooks.tryRecvGroup(reader, true)).toEqual({ kind: "idle" });
		const fill = await requests.requestedFill();
		if (!fill) throw new Error("expected a fill below the start");
		const missing = new StreamError(StreamCode.NotFound);
		fill.refuseGroups(0n, 3n, missing);
		fill.close();
		expect(hooks.tryRecvGroup(reader, true)).toEqual({ kind: "idle" });

		// The empty answer leaves only the unrelated feed, with the same aggregate START.
		hooks.startTrack(producer, { start: 3n, resolved: true, feed: [{ start: 3n, end: 5n }] });
		expect(hooks.tryRecvGroup(reader, true)).toMatchObject({ kind: "drop", start: 0n, end: 3n, reason: "drop" });
	} finally {
		reader.close();
		requests.close();
		producer.close();
	}
});

test("a bounded lite-07 reader ages out a deferred fill refusal", async () => {
	const clock = manualTime(0);
	const producer = receivedTrack();
	hooks.proveTrack(producer);
	const requests = producer.requests();
	const reader = producer.subscribe(withMax({ ranges: [{ end: 2n }], delay: { max: Duration.millis(50) } }));
	try {
		putGroup(producer, 0n);
		(await reader.recvGroup())?.close();
		hooks.startTrack(producer, { start: 2n, resolved: true, feed: [{ start: 0n, end: 4n }] });
		putGroup(producer, 2n);
		(await reader.recvGroup())?.close();
		expect(hooks.tryRecvGroup(reader, true)).toEqual({ kind: "idle" });
		const fill = await requests.requestedFill();
		if (!fill) throw new Error("expected a fill for the hole below the start");
		expect([fill.start, fill.end]).toEqual([1n, 2n]);
		fill.refuseGroups(1n, 2n, new StreamError(StreamCode.NotFound));
		fill.close();
		expect(hooks.tryRecvGroup(reader, true)).toEqual({ kind: "idle" });
		const ended = reader.recvGroup();
		expect(await isPending(ended)).toBe(true);
		await clock.advanceTo(50);
		expect(await ended).toBeUndefined();
		expect(hooks.tryRecvGroup(reader, true)).toMatchObject({
			kind: "drop",
			start: 1n,
			end: 2n,
			reason: "old",
		});
		expect(await reader.recvGroup()).toBeUndefined();
	} finally {
		reader.close();
		requests.close();
		producer.close();
	}
});

test("an ordered lite-07 reader names the gap when it ages out a deferred fill refusal", async () => {
	const clock = manualTime(0);
	const producer = receivedTrack();
	hooks.proveTrack(producer);
	const requests = producer.requests();
	const reader = producer.subscribe(latest(Duration.millis(50))).ordered();
	try {
		putGroup(producer, 0n);
		const first = reader.tryNextItem();
		expect(first).toMatchObject({ kind: "group", group: { start: 0n } });
		if (first?.kind === "group") first.group.close();

		hooks.startTrack(producer, { start: 2n, resolved: true, feed: [{ start: 0n, end: 4n }] });
		putGroup(producer, 2n);
		expect(reader.tryNextItem()).toBeUndefined();
		const fill = await requests.requestedFill();
		if (!fill) throw new Error("expected a fill for the hole below the start");
		expect([fill.start, fill.end]).toEqual([1n, 2n]);
		fill.refuseGroups(1n, 2n, new StreamError(StreamCode.NotFound));
		fill.close();
		expect(reader.tryNextItem()).toBeUndefined();

		await clock.advanceTo(50);
		expect(reader.tryNextItem()).toMatchObject({
			kind: "gap",
			start: 1n,
			end: 2n,
			error: { code: StreamCode.Old },
		});
		const next = reader.tryNextItem();
		expect(next).toMatchObject({ kind: "group", group: { start: 2n } });
		if (next?.kind === "group") next.group.close();
	} finally {
		reader.close();
		requests.close();
		producer.close();
	}
});

test.each(["the range moves", "the feed ends"] as const)("a kept-out fill is withdrawn when %s", async (stop) => {
	const clock = manual();
	const pool = new Pool({ expiry: Duration.millis(10_000) });
	const unpooled = new TrackProducer("test", {});
	hooks.poolTrack(unpooled, pool);
	const producer = unpooled.accept({ maxAge: null });
	hooks.receiveTrack(producer);
	// Its wire names every start, so the feed owes a missing group however long it takes.
	hooks.proveTrack(producer);
	const requests = producer.requests();
	const fills: FillGroups[] = [];
	void (async () => {
		for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill()) fills.push(fill);
	})();
	try {
		for (const key of [0n, 6n]) {
			const group = hooks.createEmpty(producer, key);
			group.writeFrame({ payload: new Uint8Array(1), timestamp: Timestamp.unscaled(key) });
			group.finish();
		}
		const sub = producer.subscribe({ ranges: [{ start: 0n, end: 6n }] });
		expect(sub.tryRecvGroup()?.start).toBe(6n);
		expect(sub.tryRecvGroup()?.start).toBe(0n);
		sub.withRange({ start: { included: 6n }, end: { excluded: 7n } });
		const ended = sub.recvGroup();
		hooks.skipTrackGroups(producer, 3n, 6n);
		await clock.advance(Duration.millis(60_000));
		hooks.skipTrackGroups(producer, 1n, 3n);
		await clock.advance(Duration.ZERO);
		expect(await isPending(ended)).toBe(true);
		expect(fills.map((fill) => [fill.start, fill.end])).toEqual([[3n, 6n]]);
		expect(fills[0].isWanted(3n)).toBe(true);

		if (stop === "the range moves") {
			sub.withRange({ start: { included: 7n }, end: { excluded: 8n } });
			await clock.advance(Duration.ZERO);
			// 7 has yet to arrive, and nobody waits on the kept-out fill.
			expect(await isPending(ended)).toBe(true);
		} else {
			producer.finishAt({ group: 7n, frame: 0 });
			expect(await ended).toBeUndefined();
		}
		expect(fills[0].isWanted(3n)).toBe(false);
		sub.close();
	} finally {
		requests.close();
		producer.close();
	}
});

// A read that ended once a fill refused its kept-out keys stays ended: polled again, it asks nothing.
test("a kept-out key a fill refused stays given up once the read ends", async () => {
	const clock = manual();
	const pool = new Pool({ expiry: Duration.millis(10_000) });
	const unpooled = new TrackProducer("test", {});
	hooks.poolTrack(unpooled, pool);
	const producer = unpooled.accept({ maxAge: null });
	hooks.receiveTrack(producer);
	// Its wire names every start, so the feed owes a missing group however long it takes.
	hooks.proveTrack(producer);
	const requests = producer.requests();
	const fills: FillGroups[] = [];
	void (async () => {
		for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill()) fills.push(fill);
	})();
	try {
		for (const key of [0n, 6n]) {
			const group = hooks.createEmpty(producer, key);
			group.writeFrame({ payload: new Uint8Array(1), timestamp: Timestamp.unscaled(key) });
			group.finish();
		}
		const sub = producer.subscribe({ ranges: [{ start: 0n, end: 6n }] });
		expect(sub.tryRecvGroup()?.start).toBe(6n);
		expect(sub.tryRecvGroup()?.start).toBe(0n);
		sub.withRange({ start: { included: 6n }, end: { excluded: 7n } });
		const ended = sub.recvGroup();
		hooks.skipTrackGroups(producer, 3n, 6n);
		await clock.advance(Duration.millis(60_000));
		hooks.skipTrackGroups(producer, 1n, 3n);
		await clock.advance(Duration.ZERO);
		expect(fills.map((fill) => [fill.start, fill.end])).toEqual([[3n, 6n]]);
		fills[0].refuseGroups(3n, 6n, new Error("not found"));
		expect(await ended).toBeUndefined();

		expect(await sub.recvGroup()).toBeUndefined();
		await clock.advance(Duration.ZERO);
		expect(fills).toHaveLength(1);
		sub.close();
	} finally {
		requests.close();
		producer.close();
	}
});

// A forgotten kept-out run spanning a history range and a live join is judged per budget: the live
// part gone stale is given up, while the history part, which never goes stale, stays asked.
test("a forgotten kept-out run is judged by each range's budget", async () => {
	const clock = manual();
	const pool = new Pool({ expiry: Duration.millis(10_000) });
	const unpooled = new TrackProducer("test", {});
	hooks.poolTrack(unpooled, pool);
	const producer = unpooled.accept({ maxAge: null });
	hooks.receiveTrack(producer);
	const requests = producer.requests();
	const fills: FillGroups[] = [];
	void (async () => {
		for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill()) fills.push(fill);
	})();
	const write = (key: bigint) => {
		const group = hooks.createEmpty(producer, key);
		group.writeFrame({ payload: new Uint8Array(1), timestamp: Timestamp.unscaled(key) });
		group.finish();
	};
	try {
		write(0n);
		write(6n);
		const sub = producer.subscribe({
			ranges: [
				{ start: 0n, end: 2n },
				{ start: { live: { min: null, max: Duration.millis(1_000) } }, end: 7n },
			],
		});
		expect(sub.tryRecvGroup()?.start).toBe(6n);
		expect(sub.tryRecvGroup()?.start).toBe(0n);
		sub.withRange({ start: { included: 6n }, end: { excluded: 8n } });
		const next = sub.recvGroup();
		hooks.skipTrackGroups(producer, 1n, 6n);
		await clock.advance(Duration.ZERO);
		expect(await isPending(next)).toBe(true);

		// Past the pool's idle window the track forgot the skip, so the read asks for it all once 7
		// would otherwise end it, a run per budget.
		await clock.advance(Duration.millis(60_000));
		write(7n);
		expect((await next)?.start).toBe(7n);
		const ended = sub.recvGroup();
		await clock.advance(Duration.ZERO);
		expect(await isPending(ended)).toBe(true);
		expect(fills.map((fill) => [fill.start, fill.end])).toEqual([
			[1n, 3n],
			[3n, 6n],
		]);

		// 3 to 5 go stale behind 7, but 1 and 2 never do.
		await clock.advance(Duration.millis(2_000));
		expect(await isPending(ended)).toBe(true);
		expect(fills[0].isWanted(1n)).toBe(true);
		expect(fills[1].isWanted(3n)).toBe(false);
		hooks.skipTrackGroups(producer, 1n, 3n);
		expect(await ended).toBeUndefined();
		sub.close();
	} finally {
		requests.close();
		producer.close();
	}
});

// A local track with a history handler keeps the skip directly above each cached group while that
// group stays, so a read across two held groups never asks a fill for keys its publisher skipped;
// once the group below leaves, its run expires like any other, for the handler to answer again. The
// Rust `a_local_skip_between_held_groups_outlives_its_expiry` covers a live-only track instead,
// which keeps its skips.
test("a local skip between held groups outlives its expiry", async () => {
	const clock = manual();
	const pool = new Pool({ expiry: Duration.millis(10_000) });
	const unpooled = new TrackProducer("test", {});
	hooks.poolTrack(unpooled, pool);
	const producer = unpooled.accept({ timescale: Timescale.MILLI, maxAge: null });
	const requests = producer.requests();
	const fills: FillGroups[] = [];
	void (async () => {
		for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill()) fills.push(fill);
	})();
	// An ordered read from group 1000, which reads (and so keeps) every group it reaches.
	const read = async () => {
		const reader = producer.subscribe({ ranges: [{ start: 1000n }] }).ordered();
		const items: string[] = [];
		for (let item = reader.tryNextItem(); item; item = reader.tryNextItem()) {
			if (item.kind === "gap") items.push(`gap${item.start}..${item.end}`);
			else {
				items.push(`g${item.group.start}`);
				hooks.refreshGroup(item.group);
				item.group.close();
			}
		}
		await clock.advance(Duration.ZERO);
		reader.close();
		return items;
	};
	const asked = () => fills.map((fill) => [fill.start, fill.end]);
	try {
		for (const millis of [1000, 3000, 4000]) {
			const group = hooks.appendEmpty(producer, Timestamp.fromMillis(millis));
			group.writeFrame(textFrame("x", Timestamp.fromMillis(millis)));
			group.finish();
		}
		const held = ["g1000", "g3000", "g4000"];
		expect(await read()).toEqual(held);
		// Reading them again keeps the groups past their runs' expiry.
		await clock.advance(Duration.millis(6_000));
		expect(await read()).toEqual(held);
		await clock.advance(Duration.millis(7_000));
		pool.sweep();
		expect(await read()).toEqual(held);
		expect(asked()).toEqual([]);

		// Only 3000 is read again, so 1000 idles out and the run it kept goes with it.
		await clock.advance(Duration.millis(6_000));
		const reader = producer.subscribe({ ranges: [{ start: 0n }] });
		const group = hooks.cachedGroup(reader, 3000n);
		if (!group) throw new Error("group 3000 is cached");
		hooks.refreshGroup(group);
		group.close();
		await clock.advance(Duration.millis(6_000));
		// The sweep forgets the run once the next one finds it due.
		pool.sweep();
		pool.sweep();
		expect(hooks.givenUp(reader, 2000n).error).toBeUndefined();
		expect(hooks.givenUp(reader, 3500n).error).toBeDefined();
		reader.close();
	} finally {
		requests.close();
		producer.close();
	}
});

// A received copy keeps the skip above each group it caches, so a reader of cached groups asks its
// upstream for none of the gaps between them. The skip goes with the group below it, and a stale
// drop, which a wider reader may overturn, never stays. Mirrors the Rust
// `a_received_skip_between_held_groups_outlives_its_expiry`.
test("a received skip between held groups outlives its expiry", async () => {
	const clock = manual();
	const pool = new Pool({ expiry: Duration.millis(10_000) });
	const unpooled = new TrackProducer("test", {});
	hooks.poolTrack(unpooled, pool);
	const producer = unpooled.accept({ maxAge: null });
	hooks.receiveTrack(producer);
	hooks.proveTrack(producer);
	const requests = producer.requests();
	const fills: FillGroups[] = [];
	void (async () => {
		for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill()) fills.push(fill);
	})();
	const read = async () => {
		const reader = producer.subscribe({ ranges: [{ start: 0n, end: 39n }] }).ordered();
		const keys: bigint[] = [];
		for (let item = reader.tryNextItem(); item; item = reader.tryNextItem()) {
			if (item.kind === "gap") continue;
			keys.push(item.group.start);
			hooks.refreshGroup(item.group);
			item.group.close();
		}
		await clock.advance(Duration.ZERO);
		reader.close();
		return keys;
	};
	const held = [0n, 10n, 20n, 30n];
	const probe = producer.subscribe();
	const skipped = () => [5n, 15n, 25n].filter((key) => hooks.holeEnd(probe, key, false) !== undefined);
	try {
		for (const key of held) {
			const group = hooks.createEmpty(producer, key);
			group.writeFrame({ payload: new Uint8Array(1), timestamp: Timestamp.unscaled(key) });
			group.finish();
			hooks.skipTrackGroups(producer, key + 1n, key + 10n);
		}
		hooks.dropTrackGroups(producer, 40n, 41n, staleHole(0));
		expect(await read()).toEqual(held);
		// Reading them again keeps the groups past their skips' expiry.
		await clock.advance(Duration.millis(6_000));
		expect(await read()).toEqual(held);
		await clock.advance(Duration.millis(7_000));
		pool.sweep();
		expect(await read()).toEqual(held);
		expect(fills).toEqual([]);
		expect(skipped()).toEqual([5n, 15n, 25n]);
		expect(hooks.givenUp(probe, 40n).error).toBeUndefined();

		// Nobody reads the groups any more, so their skips go with them.
		await clock.advance(Duration.millis(20_000));
		pool.sweep();
		pool.sweep();
		expect(skipped()).toEqual([]);
	} finally {
		probe.close();
		requests.close();
		producer.close();
	}
});

// A bounded read owes the keys its local floor keeps out until a skip accounts for them. One its
// track forgot once the pool's idle window passed is unknown again, so the read asks a fill for it
// rather than wait for good, and ends on the upstream's answer. Mirrors the Rust
// `a_bounded_read_asks_again_for_a_kept_out_skip_its_track_forgot`.
test("a bounded read asks again for a kept-out skip its track forgot", async () => {
	const clock = manual();
	const pool = new Pool({ expiry: Duration.millis(10_000) });
	const unpooled = new TrackProducer("test", {});
	hooks.poolTrack(unpooled, pool);
	const producer = unpooled.accept({ maxAge: null });
	hooks.receiveTrack(producer);
	// Its wire names every start, so the feed owes a missing group however long it takes.
	hooks.proveTrack(producer);
	const requests = producer.requests();
	const fills: FillGroups[] = [];
	void (async () => {
		for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill()) fills.push(fill);
	})();
	try {
		for (const key of [0n, 6n]) {
			const group = hooks.createEmpty(producer, key);
			group.writeFrame({ payload: new Uint8Array(1), timestamp: Timestamp.unscaled(key) });
			group.finish();
		}
		const sub = producer.subscribe({ ranges: [{ start: 0n, end: 6n }] });
		expect(sub.tryRecvGroup()?.start).toBe(6n);
		expect(sub.tryRecvGroup()?.start).toBe(0n);
		sub.withRange({ start: { included: 6n }, end: { excluded: 7n } });
		const ended = sub.recvGroup();
		hooks.skipTrackGroups(producer, 3n, 6n);
		await clock.advance(Duration.ZERO);
		expect(await isPending(ended)).toBe(true);
		// The feed still owes 1 and 2.
		expect(fills).toEqual([]);

		await clock.advance(Duration.millis(60_000));
		hooks.skipTrackGroups(producer, 1n, 3n);
		await clock.advance(Duration.ZERO);
		expect(await isPending(ended)).toBe(true);
		expect(fills.map((fill) => [fill.start, fill.end])).toEqual([[3n, 6n]]);
		// The upstream's answer, which a session records as the subscription's own skip.
		hooks.skipTrackGroups(producer, 3n, 6n);
		expect(await ended).toBeUndefined();
		sub.close();
	} finally {
		requests.close();
		producer.close();
	}
});

// A live join added behind a reader caught up at the live edge hands out the cached groups it
// reaches back to, though the reader's own budget already gave up everything below the groups
// it read: no range covered those, so none was judged.
test("a join added behind a caught-up read hands out what it reaches", () => {
	manualTime(0);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: Duration.secs(30) });
	try {
		const read = (subscriber: ReturnType<typeof producer.subscribe>) => {
			const got: bigint[] = [];
			for (let group = subscriber.tryRecvGroup(); group; group = subscriber.tryRecvGroup()) got.push(group.start);
			return got;
		};
		putGroup(producer, 0n, 0);
		putGroup(producer, 1000n, 1000);
		const edge: Range = { start: { live: { min: null, max: Duration.ZERO } } };
		const subscriber = producer.subscribe({ ranges: [edge] });
		expect(read(subscriber)).toEqual([1000n]);
		putGroup(producer, 2000n, 2000);
		expect(read(subscriber)).toEqual([2000n]);
		const behind: Range = { start: { live: { min: null, max: Duration.secs(30) } } };
		subscriber.update({ ranges: [edge, behind] });
		expect(read(subscriber)).toEqual([0n]);
		subscriber.close();
	} finally {
		producer.close();
	}
});

test("a compressed frame advances the live join edge on open", () => {
	manualTime(0);
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, compression: "deflate" });
	try {
		putGroup(producer, 0n, 0);
		const live = hooks.createEmpty(producer, 100n);
		live.writeFrame(textFrame("head", Timestamp.fromMillis(100)));
		const frame = live.createFrame({ size: 0, timestamp: Timestamp.fromMillis(1100) });
		const delay = Duration.millis(500);
		const subscriber = producer.subscribe({ ranges: [{ start: { live: { min: delay, max: delay } } }] });
		expect(subscriber.tryRecvGroup()?.start).toBe(100n);
		frame.finish().finish();
		subscriber.close();
	} finally {
		producer.close();
	}
});

// A range added behind a reader caught up at the live edge of a relay's copy holding only its
// newest groups hands out the older group its upstream sends after the update, though the reader's
// own budget folded that gap before any range held it. Mirrors the Rust
// `a_range_added_behind_a_caught_up_relay_read_hands_out_what_arrives_later`.
test("a range added behind a caught-up relay read hands out what arrives later", () => {
	manualTime(0);
	const producer = receivedTrack();
	try {
		const read = (subscriber: ReturnType<typeof producer.subscribe>) => {
			const got: bigint[] = [];
			for (let group = subscriber.tryRecvGroup(); group; group = subscriber.tryRecvGroup()) got.push(group.start);
			return got;
		};
		putGroup(producer, 5n);
		const subscriber = hooks.serves(producer.subscribe(latest(Duration.ZERO)));
		expect(read(subscriber)).toEqual([5n]);
		putGroup(producer, 6n);
		putGroup(producer, 7n);
		expect(read(subscriber)).toEqual([7n]);
		subscriber.update({ ranges: [...(latest(Duration.ZERO).ranges ?? []), { start: 3n, end: 3n }] });
		expect(read(subscriber)).toEqual([]);
		putGroup(producer, 3n);
		expect(read(subscriber)).toEqual([3n]);
		subscriber.close();
	} finally {
		producer.close();
	}
});

// Where a publisher's delivery starts, over random held groups (whole or headless) and runs given
// up: from the lower of the source's start and the lowest held group it serves, the first group
// neither given up nor held unservable, and never past the first group out. Mirrors the Rust
// `delivery_starts_at_the_first_group_it_can_serve`.
test("delivery starts at the first group it can serve", async () => {
	const key = (max: bigint) => fc.bigInt({ min: 0n, max });
	await fc.assert(
		fc.property(
			fc.uniqueArray(fc.record({ key: key(15n), whole: fc.boolean() }), {
				selector: (held) => held.key,
				minLength: 1,
				maxLength: 9,
			}),
			fc.array(fc.tuple(key(15n), fc.bigInt({ min: 1n, max: 3n })), { maxLength: 4 }),
			fc.option(key(19n), { nil: undefined }),
			(held, given, source) => {
				held.sort((a, b) => (a.key < b.key ? -1 : 1));
				// The first group out is served whole.
				held[held.length - 1].whole = true;
				const producer = hooks.pendingTrack("test");
				const subscriber = hooks.wholeGroups(producer.subscribe(withMax({ delay: { max: null } })), () => 0);
				for (const { key, whole } of held) {
					const group = whole
						? hooks.createEmpty(producer, key)
						: hooks.receiveGroup(producer, { start: key, offset: 1 });
					group.writeFrame(textFrame("x", Timestamp.fromMillis(Number(key))));
					group.finish();
				}
				// Newest first, the read hands out the last group written and holds the rest.
				const first = held[held.length - 1].key;
				expect(subscriber.tryRecvGroup()?.start).toBe(first);
				// Alternating reasons keep adjacent runs separate entries.
				const givenUp = new Runs<DropRun>(sameHole);
				given.forEach(([start, len], index) => {
					const reason = index % 2 === 0 ? "old" : "drop";
					givenUp.set(start, start + len, { start, end: start + len, reason });
				});
				const whole = new Map(held.map((group) => [group.key, group.whole]));
				const lowest = held.find((group) => group.key < first && group.whole)?.key ?? first;
				let want = source !== undefined && source < lowest ? source : lowest;
				while (want < first && (givenUp.at(want) || whole.get(want) === false)) want++;
				expect(hooks.deliveryStart(subscriber, { first, source, givenUp })).toBe(want);
				subscriber.close();
				producer.close();
			},
		),
	);
});

test("disjoint ranges on a proven copy settle at end without waiting on unasked gaps", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	hooks.receiveTrack(producer);
	hooks.proveTrack(producer);
	const sub = producer.subscribe(
		everyRange(
			{
				ranges: [
					{ start: 0n, end: 2n },
					{ start: 10n, end: 12n },
				],
			},
			{ order: "ascending" },
		),
	);
	try {
		hooks.startTrack(producer, { requested: 0n, start: 0n });
		for (const key of [0n, 1n, 10n, 11n]) {
			const group = hooks.createEmpty(producer, key);
			group.writeFrame(textFrame("x", Timestamp.fromMillis(Number(key))));
			group.finish();
		}
		hooks.endTrack(producer, { group: 12n, frame: 0 });
		hooks.settleTail(producer);
		for (const expected of [0n, 1n, 10n, 11n]) {
			const group = await sub.recvGroup();
			expect(group?.start).toBe(expected);
			group?.close();
		}
		expect(await sub.recvGroup()).toBeUndefined();
	} finally {
		sub.close();
		producer.close();
	}
});

test("local group finishAt skips its span while cached and preserves it on eviction", async () => {
	const clock = manual();
	const pool = new Pool({ expiry: Duration.millis(100) });
	const producer = new TrackProducer("test", { maxAge: null });
	hooks.poolTrack(producer, pool);
	hooks.startsAtKeys(producer);
	const requests = producer.requests();
	const asked: [bigint, bigint][] = [];
	void (async () => {
		for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill()) {
			asked.push([fill.start, fill.end]);
			fill.refuseGroups(fill.start, fill.end, new Error("unexpected"));
		}
	})();
	try {
		const group = hooks.createEmpty(producer, 10n);
		group.writeFrame(textFrame("x", Timestamp.unscaled(10n)));
		group.finishAt(20n);

		const sub = producer.subscribe({ ranges: [{ start: 10n, end: 19n }] });
		const got = await sub.recvGroup();
		expect(got?.start).toBe(10n);
		got?.close();
		expect(await sub.recvGroup()).toBeUndefined();
		expect(asked).toEqual([]);
		sub.close();

		// A newer group demotes 10 so pool expiry evicts it; its span 11..20 stays skipped.
		const later = hooks.createEmpty(producer, 20n);
		later.writeFrame(textFrame("y", Timestamp.unscaled(20n)));
		later.finish();
		await clock.advance(Duration.millis(200));
		const trigger = hooks.createEmpty(producer, 21n);
		trigger.writeFrame(textFrame("z", Timestamp.unscaled(21n)));
		trigger.finish();
		expectEvicted(producer, [10n, 20n, 21n], [10n, 20n]);

		const after = producer.subscribe({ ranges: [{ start: 11n, end: 19n }] });
		expect(await after.recvGroup()).toBeUndefined();
		expect(asked).toEqual([]);
		after.close();
	} finally {
		requests.close();
		producer.close();
	}
});

test("a sparse live track coalesces reported runs and keeps bounded records", async () => {
	const clock = manual();
	const spacing = 17n;
	const base = 1_000_003n;
	const producer = new TrackProducer("sparse", { timescale: Timescale.MILLI, maxAge: null });
	hooks.startsAtKeys(producer);

	const wireSub = producer.subscribe(withMax({ delay: { max: Duration.millis(200) } }));
	const wire = hooks.wire(wireSub);
	const ordered = producer.subscribe({ ranges: [{ start: base }] }).ordered();
	const staleProducer = new TrackProducer("stale", { timescale: Timescale.MILLI, maxAge: null });
	putGroup(staleProducer, 0n, 0);
	const lagging = staleProducer.subscribe(withMax({ delay: { max: Duration.millis(200) } }));
	try {
		let maxDelivered = 0;
		for (let n = 0n; n < 300n; n++) {
			const key = base + n * spacing;
			const group = producer.appendGroup(textFrame("x", Timestamp.fromMillis(Number(key))));
			group.finishAt(key + spacing);
			hooks.skipTrackGroups(producer, key + 1n, key + spacing);
			await clock.advance(Duration.millis(Number(spacing)));

			const got = wireSub.tryRecvGroup();
			expect(got?.start).toBe(key);
			got?.close();
			wire.tell(key, key + 1n);
			while (hooks.tryDrop(wireSub)) {}
			expect(hooks.reportedRuns(wireSub)).toBeLessThanOrEqual(2);
			maxDelivered = Math.max(maxDelivered, hooks.deliveredRuns(wireSub));

			// Lagging viewer receiving alternating stale drops and skips coalesces into 1 run.
			hooks.dropTrackGroups(staleProducer, key, key + 1n, staleHole(200));
			hooks.skipTrackGroups(staleProducer, key + 1n, key + spacing);
			while (hooks.tryDrop(lagging)) {}
			expect(hooks.reportedRuns(lagging)).toBeLessThanOrEqual(2);

			const item = await ordered.nextItem();
			expect(item?.kind).toBe("group");
			if (item?.kind === "group") {
				expect(item.group.start).toBe(key);
				item.group.close();
			}
		}
		expect(maxDelivered).toBeLessThanOrEqual(20);
	} finally {
		ordered.close();
		lagging.close();
		staleProducer.close();
		wireSub.close();
		producer.close();
	}
});

// Read every group an arrival read is handed, closing each, and return their keys.
function drainArrivals(reader: ReturnType<TrackProducer["subscribe"]>): bigint[] {
	const keys: bigint[] = [];
	for (let group = reader.tryRecvGroup(); group; group = reader.tryRecvGroup()) {
		keys.push(group.start);
		group.close();
	}
	return keys;
}

// Land group `key` at `millis`, finished whole one key on: it reaches only that far, so no budget
// wider than its age offers it again.
function putWhole(producer: TrackProducer, key: bigint, millis: number) {
	const group = hooks.createEmpty(producer, key);
	group.writeFrame(textFrame("x", Timestamp.fromMillis(millis)));
	group.finishAt(key + 1n);
}

// A copy from before lite-07 let its oldest groups go while an upstream session can still bring them
// back: a later join reaching back that far asks for them, rather than start past them. Mirrors the
// Rust `a_join_on_a_received_copy_asks_again_for_what_the_cache_let_go_of`.
test("track: a join on a received copy asks again for what the cache let go of", async () => {
	for (const served of [true, false]) {
		const clock = manualTime(10_000);
		const producer = new TrackProducer("test", { maxAge: null });
		hooks.receiveTrack(producer);
		hooks.startsAtKeys(producer);
		const requests = served ? producer.requests() : undefined;
		try {
			for (const key of [0n, 1n, 2n]) {
				const group = hooks.createEmpty(producer, key);
				group.writeFrame(textFrame("x", Timestamp.unscaled(key)));
				group.finish();
			}
			// Idle past the cache's window, all but the newest is let go.
			await clock.advanceTo(10_000 + CACHE_WINDOW_MS + SWEEP_LAG_MS);
			expectEvicted(producer, [0n, 1n, 2n], [0n, 1n]);
			const reader = producer.subscribe({ ranges: [{}] });
			const asked = requests?.requestedFill();
			expect(drainGroups(reader)).toEqual([2n]);
			const fill = await asked;
			expect(fill && [fill.start, fill.end]).toEqual(served ? [0n, 2n] : undefined);
			reader.close();
		} finally {
			requests?.close();
			producer.close();
			clock.installed.close();
		}
	}
});

// A group the cache let go of that landed late keeps the stretch below it owed, whichever way a fill's
// stale give-up reaches the stretch: judged when the fill is asked, or when the one out for it ages. The
// stretch above it is judged by its own, older successor.
test("a departed late group keeps its stretch of a stalled fill", async () => {
	for (const when of ["before", "asked", "after"] as const) {
		const clock = manual();
		const producer = new TrackProducer("audio", { timescale: Timescale.MILLI, maxAge: null });
		hooks.poolTrack(producer, new Pool({ expiry: Duration.millis(15_000) }));
		hooks.receiveTrack(producer);
		const requests = producer.requests();
		const fills: FillGroups[] = [];
		void (async () => {
			for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill())
				fills.push(fill);
		})();
		const owed = (key: bigint) => fills.some((fill) => fill.isWanted(key));
		try {
			let reader = when === "after" ? undefined : producer.subscribe(within(30_000));
			putGroup(producer, 10n, 10);
			if (reader && when === "asked") {
				drainArrivals(reader);
				await yieldNow();
			}
			await clock.advance(Duration.millis(20_000));
			putGroup(producer, 5n, 5);
			// Idle past the cache's window, 5 is let go while 10, the newest, is kept.
			await clock.advance(Duration.millis(20_000));
			reader ??= producer.subscribe(within(30_000));
			drainArrivals(reader);
			await yieldNow();
			// 5 arrived 20 s ago, 10 a full 40 s ago.
			for (let key = 0n; key < 5n; key++) expect({ key, owed: owed(key) }).toEqual({ key, owed: true });
			for (let key = 5n; key < 10n; key++) expect({ key, owed: owed(key) }).toEqual({ key, owed: false });
			reader.close();
		} finally {
			requests.close();
			producer.close();
		}
	}
});

// A read by arrival never raises its key cursor. An old skip must not pin
// the delivery floor or the fill verdicts above it, even with no max age.
test("an arrival read holds fill verdicts only within its budget", async () => {
	const clock = manual();
	const producer = new TrackProducer("audio", { timescale: Timescale.MILLI, maxAge: null });
	hooks.receiveTrack(producer);
	const requests = producer.requests();
	void (async () => {
		for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill());
	})();
	try {
		putGroup(producer, 0n, 0);
		const reader = hooks.serves(producer.subscribe(latest(Duration.millis(100))));
		expect(drainArrivals(reader)).toEqual([0n]);
		hooks.skipTrackGroups(producer, 3n, 20n);
		putGroup(producer, 20n, 20);
		expect(drainArrivals(reader)).toEqual([20n]);
		// 2 lands once 20 arrived a full budget ago. It stays cached throughout.
		await clock.advance(Duration.millis(120));
		putWhole(producer, 2n, 2);
		expect(drainArrivals(reader)).toEqual([]);
		let most = 0;
		let steps = 0;
		const groups = DEFAULT_EXPIRY.asMillis() / 20;
		for (let ms = 40n; ms < 40n + BigInt(groups) * 20n; ms += 20n) {
			hooks.skipTrackGroups(producer, ms - 19n, ms);
			putGroup(producer, ms, Number(ms));
			await clock.advance(Duration.millis(20));
			drainArrivals(reader);
			most = Math.max(most, hooks.fillRuns(reader));
			steps = Math.max(steps, hooks.fillFloorSteps(reader));
		}
		// One per skipped stretch the 100 ms budget spans, plus the one its oldest group's successor
		// still reaches into, where it held one per group since the join.
		expect(most).toBeLessThanOrEqual(100 / 20 + 1);
		// The fill floor keeps two steps per doubling of the groups it passed, where it kept one per group.
		expect(hooks.deliveredRuns(reader)).toBeLessThanOrEqual(100 / 20 + 2);
		expect(steps).toBeLessThanOrEqual(2 * Math.log2(groups) + 2);
		reader.close();
	} finally {
		requests.close();
		producer.close();
	}
});

// A handler-less received copy refuses what its reader misses, once the feed stops waiting for it,
// and an arrival read lets go of each refusal once it stops reading those keys, so a stale run per
// stretch, each one wider than the verdict's budget so it settles nothing, keeps it bounded too.
test("an arrival read of a handler-less copy holds refusals only within its budget", async () => {
	const clock = manual();
	const producer = new TrackProducer("audio", { timescale: Timescale.MILLI, maxAge: null });
	hooks.receiveTrack(producer);
	try {
		putGroup(producer, 0n, 0);
		const reader = producer.subscribe(latest(Duration.millis(100)));
		expect(drainArrivals(reader)).toEqual([0n]);
		let most = 0;
		const groups = DEFAULT_EXPIRY.asMillis() / 20;
		for (let ms = 20n; ms < 20n + BigInt(groups) * 20n; ms += 20n) {
			hooks.dropTrackGroups(producer, ms - 19n, ms, staleHole(50));
			putGroup(producer, ms, Number(ms));
			await clock.advance(Duration.millis(20));
			drainArrivals(reader);
			while (hooks.tryDrop(reader));
			most = Math.max(most, hooks.fillRuns(reader));
		}
		// One per stretch the 100 ms budget spans, plus the one its oldest group's successor still reaches
		// into, each held both as given up and as refused.
		expect(most).toBeLessThanOrEqual(2 * (100 / 20 + 1));
		reader.close();
	} finally {
		producer.close();
	}
});

test("a late empty group does not reopen fills already past the media budget", async () => {
	const clock = manual();
	const producer = new TrackProducer("audio", { timescale: Timescale.MILLI, maxAge: null });
	hooks.receiveTrack(producer);
	const requests = producer.requests();
	const asked: [bigint, bigint][] = [];
	void (async () => {
		for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill())
			asked.push([fill.start, fill.end]);
	})();
	const owes29 = () => asked.some(([start, end]) => start <= 29n && 29n < end);
	try {
		putGroup(producer, 10n, 10);
		const reader = hooks.serves(producer.subscribe(latest(Duration.millis(50))));
		expect(drainArrivals(reader)).toEqual([10n]);
		putGroup(producer, 40n, 40);
		expect(drainArrivals(reader)).toEqual([40n]);
		// 12 lands once 40 arrived a full budget ago: skipped, and cached, it holds the hand-out floor
		// under the gaps above it.
		await clock.advance(Duration.millis(60));
		putWhole(producer, 12n, 12);
		expect(drainArrivals(reader)).toEqual([]);
		// 40 reaches 60, 240 ms behind the edge at 300, so the fill floor passes it under either budget.
		for (const key of [60n, 300n]) {
			putGroup(producer, key, Number(key));
			expect(drainArrivals(reader)).toEqual([key]);
		}
		// Past the grace, the feed owes none of the gaps.
		await clock.advance(GRACE);
		reader.update(latest(Duration.millis(200)));
		drainArrivals(reader);
		await yieldNow();
		expect(owes29()).toBe(false);
		// 30 restarts the wall clock, but 40 still bounds the hole by media time.
		hooks.createEmpty(producer, 30n).finish();
		drainArrivals(reader);
		await yieldNow();
		expect(owes29()).toBe(false);
		reader.close();
	} finally {
		requests.close();
		producer.close();
	}
});

// Where an arrival read's fill floor walks, over random groups landing in any order (stamped, empty,
// headless, or yet to start), groups starting, budgets moving, and the cache evicting: the lowest key
// it has not handed out that media time judged alone does not put past the widest budget, as a reader
// that never walked judges it, including while a group it holds has yet to start.
test("an arrival read's fill floor walks to where each key judged alone puts it", async () => {
	type Op =
		| { kind: "land"; key: bigint; form: "stamped" | "empty" | "headless" | "open" }
		| { kind: "start"; index: number; empty: boolean }
		| { kind: "advance"; ms: number }
		| { kind: "budget"; max: number };
	const op: fc.Arbitrary<Op> = fc.oneof(
		{
			weight: 6,
			arbitrary: fc.record({
				kind: fc.constant("land" as const),
				key: fc.bigInt({ min: 3n, max: 400n }),
				form: fc.constantFrom(
					"stamped" as const,
					"stamped" as const,
					"empty" as const,
					"headless" as const,
					"open" as const,
				),
			}),
		},
		{
			weight: 1,
			arbitrary: fc.record({ kind: fc.constant("start" as const), index: fc.nat(), empty: fc.boolean() }),
		},
		{
			weight: 2,
			arbitrary: fc.record({ kind: fc.constant("advance" as const), ms: fc.integer({ min: 1, max: 300 }) }),
		},
		{
			weight: 1,
			arbitrary: fc.record({ kind: fc.constant("budget" as const), max: fc.constantFrom(20, 50, 100, 250) }),
		},
	);
	await fc.assert(
		fc.asyncProperty(fc.array(op, { minLength: 1, maxLength: 40 }), async (ops) => {
			const clock = manual();
			const producer = new TrackProducer("audio", { timescale: Timescale.MILLI, maxAge: null });
			hooks.poolTrack(producer, new Pool({ expiry: Duration.millis(3_000) }));
			hooks.receiveTrack(producer);
			const requests = producer.requests();
			void (async () => {
				for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill());
			})();
			try {
				putGroup(producer, 0n, 0);
				const reader = producer.subscribe(latest(Duration.millis(50)));
				// 2, skipped once 1 arrived a full budget ago, holds the hand-out floor while cached.
				putGroup(producer, 1n, 1);
				drainArrivals(reader);
				await clock.advance(Duration.millis(60));
				putWhole(producer, 2n, 2);
				const landed = new Set<bigint>([0n, 1n, 2n]);
				const open: GroupProducer[] = [];
				for (const step of ops) {
					if (step.kind === "land" && !landed.has(step.key)) {
						landed.add(step.key);
						const millis = Timestamp.fromMillis(Number(step.key));
						if (step.form === "headless") {
							const group = hooks.receiveGroup(producer, { start: step.key, offset: 1 });
							group.writeFrame(textFrame("x", millis));
							group.finish();
						} else {
							const group = hooks.createEmpty(producer, step.key);
							if (step.form === "open") open.push(group);
							else {
								if (step.form === "stamped") group.writeFrame(textFrame("x", millis));
								group.finish();
							}
						}
					} else if (step.kind === "start" && open.length > 0) {
						const [group] = open.splice(step.index % open.length, 1);
						if (!step.empty) group.writeFrame(textFrame("x", Timestamp.fromMillis(Number(group.start))));
						group.finish();
					} else if (step.kind === "advance") {
						await clock.advance(Duration.millis(step.ms));
					} else if (step.kind === "budget") {
						reader.update(latest(Duration.millis(step.max)));
					}
					drainArrivals(reader);
					await yieldNow();
					const { walked, live } = hooks.fillFloor(reader);
					expect(walked).toBe(live);
				}
				reader.close();
			} finally {
				requests.close();
				producer.close();
			}
		}),
		{ numRuns: 300 },
	);
});

// A reader that reports what it gives up, as a wire publisher's does, names an aborted group its budget
// had already passed: nothing else accounts for it below the track's end. Its own track with no
// handler names only keys it produced, since the rest may still be written.
for (const handled of [false, true]) {
	for (const max of [Duration.ZERO, Duration.millis(100)]) {
		for (const min of [null, Duration.ZERO]) {
			if (min !== null && !max.isZero()) continue;
			test(`a stale aborted group is reported (handled ${handled}, min ${min?.asMillis()}, max ${max.asMillis()})`, () => {
				const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
				const requests = handled ? producer.requests() : undefined;
				appendAt(producer, 0);
				const reader = producer.subscribe({ ranges: [{ start: { live: { min, max } } }] });
				const read = () => {
					const rows: unknown[][] = [];
					for (;;) {
						const recv = hooks.tryRecvGroup(reader, true);
						if (recv.kind === "group") {
							rows.push(["group", recv.group.start]);
							recv.group.close();
						} else if (recv.kind === "drop" && recv.reason !== "skip") {
							rows.push([recv.reason, recv.start, recv.end, recv.maxAge]);
						} else if (recv.kind !== "drop") return rows;
					}
				};
				expect(read()).toEqual([["group", 0n]]);
				producer.appendGroup(textFrame("x", Timestamp.fromMillis(1000))).abort();
				putGroup(producer, 5000n, 5000);
				putGroup(producer, 9000n, 9000);
				const rows = read();
				expect(rows).toContainEqual(["group", 9000n]);
				// A handler could still serve the rest of the run, so it is named with the group.
				expect(rows).toContainEqual(["old", 1000n, handled ? 5000n : 1001n, max.asMillis()]);
				// Each verdict goes out once.
				expect(read()).toEqual([]);
				reader.close();
				requests?.close();
				producer.close();
			});
		}
	}
}

// A group landing below the newest moves the reach of the keys below it as one lost does, so the fill
// probe judges them again under unchanged terms: once stale by a successor's old arrival, a key is
// asked for again by an empty group's arrival below it.
test("an arrival read judges the keys below a late group again", async () => {
	const clock = manual();
	const producer = new TrackProducer("audio", { timescale: Timescale.MILLI, maxAge: null });
	hooks.receiveTrack(producer);
	const requests = producer.requests();
	const asked: [bigint, bigint][] = [];
	void (async () => {
		for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill())
			asked.push([fill.start, fill.end]);
	})();
	const owes29 = () => asked.some(([start, end]) => start <= 29n && 29n < end);
	try {
		putGroup(producer, 10n, 10);
		const reader = producer.subscribe(latest(Duration.millis(50)));
		expect(drainArrivals(reader)).toEqual([10n]);
		// Judged once the feed owes it no more, the gap below 40 is stale by 40's arrival, though media
		// time puts none of it past the budget.
		putGroup(producer, 40n, 40);
		await clock.advance(GRACE);
		expect(drainArrivals(reader)).toEqual([40n]);
		await yieldNow();
		expect(owes29()).toBe(false);
		hooks.createEmpty(producer, 30n).finish();
		drainArrivals(reader);
		await yieldNow();
		expect(owes29()).toBe(true);
		reader.close();
	} finally {
		requests.close();
		producer.close();
	}
});

// A reader's fold judges a gap by its own successor: an empty group landing late, after the group
// above it, restarts the wall clock while the media age is only 190 ms, so the keys below it stay owed
// after the group above goes stale, as a reader that never folded judges them.
test("an arrival read keeps the gap below a late empty group it handed out", async () => {
	const clock = manual();
	const producer = new TrackProducer("audio", { timescale: Timescale.MILLI, maxAge: null });
	try {
		putGroup(producer, 0n, 0);
		const reader = producer.subscribe(latest(Duration.millis(200)));
		expect(drainArrivals(reader)).toEqual([0n]);
		putGroup(producer, 40n, 40);
		expect(drainArrivals(reader)).toEqual([40n]);
		await clock.advance(Duration.millis(100));
		hooks.createEmpty(producer, 30n).finish();
		expect(drainArrivals(reader)).toEqual([30n]);
		// 40 arrived a full budget ago, 30 only half of one.
		await clock.advance(Duration.millis(100));
		putGroup(producer, 230n, 230);
		expect(drainArrivals(reader)).toEqual([230n]);
		expect(hooks.handedOut(reader, 29n)).toBe(false);
		putGroup(producer, 29n, 29);
		expect(drainArrivals(reader)).toEqual([29n]);
		reader.close();
	} finally {
		producer.close();
	}
});

// A closed reader judges a gap by the arrivals it kept: a group that landed late inside the gap still
// bounds the keys below it, so a fold under the group above leaves them owed.
test("a closed reader's fold keeps the keys below a late group it kept the arrival of", async () => {
	const clock = manual();
	const producer = new TrackProducer("audio", { timescale: Timescale.MILLI, maxAge: null });
	try {
		const reader = producer.subscribe(latest(Duration.millis(200)));
		for (const key of [0n, 40n, 60n]) {
			putGroup(producer, key, Number(key));
			expect(drainArrivals(reader)).toEqual([key]);
		}
		// 40 is past the budget by 60's arrival; 30 lands after it, still unread at the close.
		await clock.advance(Duration.millis(250));
		hooks.createEmpty(producer, 30n).finish();
		reader.close();
		const delivered = new Delivered();
		for (const key of [0n, 40n, 60n]) delivered.add(key);
		hooks.forgetPastBudget(reader, delivered, { budget: Budget.uniform(200), ranges: undefined });
		expect(delivered.has(29n)).toBe(false);
	} finally {
		producer.close();
	}
});

// A cached group outside the reader's window, ended by its own end at a gap's top, judges no key
// below it: their wall clock starts at 40 and their media bound is 60. Mirrors the Rust `a_reader_keeps_the_keys_below_a_fetched_group_ended_in_a_gap`.
test("a fold keeps the keys below a group outside the window ended at a gap's top", async () => {
	const clock = manual();
	const producer = new TrackProducer("audio", { timescale: Timescale.MILLI, maxAge: null });
	try {
		const reader = producer.subscribe({ ranges: [{ start: 0n, end: 20n }, { start: 40n }] });
		putGroup(producer, 0n, 0);
		putGroup(producer, 60n, 60);
		await clock.advance(Duration.millis(100));
		hooks.createEmpty(producer, 40n).finish();
		const ended = hooks.createEmpty(producer, 39n);
		ended.writeFrame(textFrame("x", Timestamp.fromMillis(39)));
		ended.finishAt(40n);
		// 60 arrived a full budget ago, 40 only half of one.
		await clock.advance(Duration.millis(100));
		putGroup(producer, 250n, 250);
		const delivered = new Delivered();
		for (const key of [0n, 40n, 60n, 250n]) delivered.add(key);
		hooks.forgetPastBudget(reader, delivered, { budget: Budget.uniform(200), ranges: undefined });
		expect(delivered.has(38n)).toBe(false);
		reader.close();
	} finally {
		producer.close();
	}
});

// A cached group ended by its own end judges itself by it, not by the group above, whose leading
// frames may start before that end: copies received from past their first frame, never checked
// against their neighbors. Mirrors the Rust `a_reader_keeps_a_fetched_group_its_own_end_keeps_fresh`.
test("a fold keeps a group outside the window its own end keeps fresh", async () => {
	const clock = manual();
	const producer = new TrackProducer("audio", { timescale: Timescale.MILLI, maxAge: null });
	try {
		const reader = producer.subscribe({ ranges: [{ start: 0n, end: 20n }, { start: 200n }] });
		putGroup(producer, 0n, 0);
		for (const [key, first] of [
			[200n, 150],
			[230n, 160],
		] as const) {
			const group = hooks.receiveGroup(producer, { start: key, offset: 1 });
			group.writeFrame(textFrame("x", Timestamp.fromMillis(first)));
			group.finish();
		}
		const ended = hooks.createEmpty(producer, 199n);
		ended.writeFrame(textFrame("x", Timestamp.fromMillis(140)));
		ended.finishAt(200n);
		await clock.advance(Duration.millis(50));
		putGroup(producer, 300n, 260);
		const delivered = new Delivered();
		for (const key of [0n, 200n, 230n, 300n]) delivered.add(key);
		hooks.forgetPastBudget(reader, delivered, { budget: Budget.uniform(100), ranges: undefined });
		// 199 ends 60 ms behind the edge, though 200 starts presenting 110 ms behind it.
		expect(delivered.has(199n)).toBe(false);
		reader.close();
	} finally {
		producer.close();
	}
});

// A fold over a gap holding many groups outside the window, each ended by its own end, finds the
// successor they share once: judging each by its own end costs no rescan of the groups above it, so
// the work grows with the groups, not their square.
test("a fold finds the successor of the groups outside the window once", async () => {
	const failed = spyOn(hooks, "groupFailed");
	// How many groups the fold looks at over a gap of `count` groups outside the window.
	const scans = async (count: bigint) => {
		const clock = manual();
		const producer = new TrackProducer("audio", { timescale: Timescale.MILLI, maxAge: null });
		try {
			const reader = producer.subscribe({ ranges: [{ start: 0n, end: 0n }, { start: count + 1n }] });
			for (let key = 0n; key <= count + 2n; key++) {
				const group = hooks.createEmpty(producer, key);
				group.writeFrame(textFrame("x", Timestamp.fromMillis(Number(key))));
				if (key >= 1n && key <= count) group.finishAt(key + 1n);
				else group.finish();
			}
			// Every key below the edge is past the budget by its successor's arrival.
			await clock.advance(Duration.millis(200));
			putGroup(producer, count + 3n, Number(count) + 1000);
			const delivered = new Delivered();
			for (const key of [0n, count + 1n, count + 2n, count + 3n]) delivered.add(key);
			failed.mockClear();
			hooks.forgetPastBudget(reader, delivered, { budget: Budget.uniform(100), ranges: undefined });
			const looked = failed.mock.calls.length;
			expect(delivered.has(count)).toBe(true);
			reader.close();
			return looked;
		} finally {
			producer.close();
		}
	};
	try {
		const once = await scans(500n);
		// Linear work at most doubles with the gap; a rescan per group quadruples it.
		expect(await scans(1000n)).toBeLessThanOrEqual(2 * once);
	} finally {
		failed.mockRestore();
	}
});

// What an arrival read's budget fold writes off, over random groups landing in any order (stamped,
// empty, or yet to start), groups starting, the clock moving, budgets moving, and the cache evicting,
// is only what each key's own successor puts past the budget then: a reader that folded asks for no
// fewer keys than one that judges each key alone. Mirrors the Rust
// `a_fold_writes_off_only_keys_stale_by_their_own_successor`. Split by max age, one at or under
// the budget writing a group off for good, so each part has its own time limit.
test.each([null, 50, 100])("a fold writes off only keys stale by their own successor, max age %p", async (maxAge) => {
	const KEYS = 120n;
	type Op =
		| { kind: "land"; key: bigint; form: "stamped" | "empty" | "open" }
		| { kind: "start"; index: number; empty: boolean }
		| { kind: "advance"; ms: number }
		| { kind: "budget"; max: number };
	const op: fc.Arbitrary<Op> = fc.oneof(
		{
			weight: 6,
			arbitrary: fc.record({
				kind: fc.constant("land" as const),
				key: fc.bigInt({ min: 0n, max: KEYS - 1n }),
				form: fc.constantFrom("stamped" as const, "stamped" as const, "empty" as const, "open" as const),
			}),
		},
		{
			weight: 1,
			arbitrary: fc.record({ kind: fc.constant("start" as const), index: fc.nat(), empty: fc.boolean() }),
		},
		{
			weight: 2,
			arbitrary: fc.record({ kind: fc.constant("advance" as const), ms: fc.integer({ min: 1, max: 300 }) }),
		},
		{
			weight: 1,
			arbitrary: fc.record({ kind: fc.constant("budget" as const), max: fc.constantFrom(20, 50, 100, 250) }),
		},
	);
	await fc.assert(
		fc.asyncProperty(
			// A cache shorter than the budget lets go of groups still bounding the keys below them.
			fc.constantFrom(150, 400),
			fc.array(op, { minLength: 40, maxLength: 80 }),
			async (expiry, ops) => {
				const clock = manual();
				const producer = new TrackProducer("audio", {
					timescale: Timescale.MILLI,
					maxAge: maxAge === null ? null : Duration.millis(maxAge),
				});
				hooks.poolTrack(producer, new Pool({ expiry: Duration.millis(expiry) }));
				hooks.receiveTrack(producer);
				const reader = producer.subscribe(latest(Duration.millis(50)));
				const foldBelow = Delivered.prototype.foldBelow;
				// A read can also retire a buffered group at the publisher's max age. Check the
				// gaps the fold closes at the fold itself, before another read changes the verdict.
				const fold = spyOn(Delivered.prototype, "foldBelow").mockImplementation(function (
					this: Delivered,
					floor,
					judged,
				) {
					for (const gap of this.gaps(0n, floor)) {
						for (let key = gap.start; key < gap.end; key++) {
							// A throw, not an `expect`: this checks thousands of keys.
							if (!hooks.staleAt(reader, key).expired())
								throw new Error(`the fold wrote off key ${key}, which is not stale`);
						}
					}
					foldBelow.call(this, floor, judged);
				});
				try {
					const landed = new Set<bigint>();
					const open: GroupProducer[] = [];
					for (const step of ops) {
						if (step.kind === "land" && !landed.has(step.key)) {
							landed.add(step.key);
							const group = hooks.createEmpty(producer, step.key);
							if (step.form === "open") open.push(group);
							else {
								if (step.form === "stamped")
									group.writeFrame(textFrame("x", Timestamp.fromMillis(Number(step.key))));
								group.finish();
							}
						} else if (step.kind === "start" && open.length > 0) {
							const [group] = open.splice(step.index % open.length, 1);
							// The cache may have let it go meanwhile.
							if (group.closed.peek() === undefined) {
								if (!step.empty)
									group.writeFrame(textFrame("x", Timestamp.fromMillis(Number(group.start))));
								group.finish();
							}
						} else if (step.kind === "advance") {
							await clock.advance(Duration.millis(step.ms));
						} else if (step.kind === "budget") {
							reader.update(latest(Duration.millis(step.max)));
						}
						drainArrivals(reader);
					}
				} finally {
					fold.mockRestore();
					reader.close();
					producer.close();
				}
			},
		),
		{
			// 201 runs across the three max ages.
			numRuns: 67,
			// Seed -1986062983, reduced to the steps that retire key 1 while draining arrivals.
			examples:
				maxAge !== 50
					? []
					: [
							[
								150,
								[
									{ kind: "land", key: 0n, form: "stamped" },
									{ kind: "advance", ms: 1 },
									{ kind: "budget", max: 20 },
									{ kind: "land", key: 16n, form: "stamped" },
									{ kind: "advance", ms: 20 },
									{ kind: "land", key: 1n, form: "stamped" },
									{ kind: "land", key: 66n, form: "stamped" },
									{ kind: "land", key: 2n, form: "open" },
									{ kind: "budget", max: 250 },
								],
							],
						],
		},
	);
});

// A lite-07 copy nothing feeds, of a track whose publisher keeps groups for `maxAge`, holding groups 0
// and 1000 whole. Mirrors the Rust `unfed_copy`.
function unfedCopy(maxAge: Duration | null) {
	const producer = receivedTrack({ timescale: Timescale.MILLI, maxAge });
	hooks.proveTrack(producer);
	hooks.startTrack(producer, { start: 0n, resolved: true, feed: [] });
	for (const key of [0n, 1000n]) landWhole(producer, key);
	return producer;
}

function landWhole(producer: TrackProducer, key: bigint, group = hooks.createEmpty(producer, key)) {
	group.writeFrame(textFrame("x", Timestamp.fromMillis(Number(key))));
	group.finishAt(key + 1n);
}

// A closed copy leaves a new read of a group past the publisher's max age to upstream, whether a
// successor or its own arrival dates it, but still serves a read that reached it in time. Mirrors the
// Rust `a_closed_copy_answers_only_within_the_max_age`.
test("a closed copy answers only within the max age", async () => {
	for (const [maxAge, atOnce] of [
		[null, true],
		[Duration.secs(1), true],
		[Duration.ZERO, false],
	] as const) {
		const clock = manualTime(0);
		const producer = unfedCopy(maxAge);
		const reader = producer.subscribe({ ranges: [{ start: 1000n, end: 1000n }] });
		hooks.skipTrackGroups(producer, 1n, 1000n);
		producer.finish();
		producer.close();
		const answers = (label: string, expected: boolean) => {
			for (const key of [0n, 1000n])
				expect([maxAge, label, key, hooks.trackAnswers(producer, { kind: "fetch", key }, true)]).toEqual([
					maxAge,
					label,
					key,
					expected,
				]);
			const read = {
				kind: "subscribe",
				ranges: [{ start: 0n, end: 1000n }],
				placed: new Map([[0, 0n]]),
			} as const;
			expect([maxAge, label, hooks.trackAnswers(producer, read, true)]).toEqual([maxAge, label, expected]);
		};
		answers("at once", atOnce);
		await clock.advanceTo(999);
		answers("just before", atOnce);
		await clock.advanceTo(1000);
		answers("after", maxAge === null);
		// Nothing could ask for it again, so a read already here takes what the copy holds.
		expect([maxAge, drainGroups(reader)]).toEqual([maxAge, [1000n]]);
		reader.close();
	}
});

// A new feed marks every group that sat unfed past the max age, not only the newest: an older one is as
// unknown at the publisher, so a new read of either asks upstream. One a feed already reaches past is
// judged by that feed instead. Mirrors the Rust `a_new_feed_lapses_every_group_past_the_max_age`.
test("a new feed lapses every group past the max age", async () => {
	for (const [age, fed, lapsed] of [
		[1000, false, true],
		[500, false, false],
		[1000, true, false],
	] as const) {
		const clock = manualTime(0);
		const producer = unfedCopy(Duration.secs(1));
		if (fed) hooks.startTrack(producer, { start: 0n, resolved: true, feed: [{ start: 0n, end: 1n << 64n }] });
		await clock.advanceTo(age);
		hooks.startTrack(producer, { start: 0n, resolved: true });
		for (const key of [0n, 1000n])
			expect([age, fed, key, hooks.producerHoldsGroup(producer, key, true)]).toEqual([age, fed, key, !lapsed]);
		producer.close();
	}
});

// A read resumes a copy that sat unfed. If the new feed aborts before it can replace
// the expired group, the reader can drain only the fresh successor.
test("an aborted feed leaves no lapsed group to drain", async () => {
	const clock = manualTime(0);
	const producer = unfedCopy(Duration.secs(1));
	await clock.advanceTo(1000);
	const reader = producer.subscribe({ ranges: [{ start: 1000n }] });
	hooks.startTrack(producer, { start: 1000n, resolved: true });
	landWhole(producer, 2000n);
	const abort = new Error("feed failed");
	hooks.abortTrack(producer, abort);
	expect(reader.tryRecvGroup()?.start).toBe(2000n);
	expect(() => reader.tryRecvGroup()).toThrow(abort);
	reader.close();
});

// A bounded feed can fail without another subscription ever replacing it.
test("a bounded feed checks for lapses when it aborts", async () => {
	const clock = manualTime(0);
	const producer = unfedCopy(Duration.secs(1));
	hooks.startTrack(producer, { start: 0n, resolved: true, feed: [{ start: 0n, end: 1001n }] });
	const reader = producer.subscribe({ ranges: [{ start: 1000n }] });
	await clock.advanceTo(1000);
	const abort = new Error("feed failed");
	hooks.abortTrack(producer, abort);
	expect(() => reader.tryRecvGroup()).toThrow(abort);
	reader.close();
});

test("a whole final group stays available on a live feed", async () => {
	const clock = manualTime(0);
	const producer = unfedCopy(Duration.secs(1));
	hooks.startTrack(producer, { start: 0n, resolved: true });
	producer.finishAt({ group: 1001n, frame: 0 });
	await clock.advanceTo(1000);
	const next = producer.subscribe({ ranges: [{ start: 1000n }] });
	expect(drainGroups(next)).toEqual([1000n]);
	next.close();
	producer.close();
});

test("a settled end keeps the last group on teardown", async () => {
	const clock = manualTime(0);
	const producer = unfedCopy(Duration.secs(1));
	hooks.startTrack(producer, { start: 0n, resolved: true, feed: [{ start: 0n, end: 1001n }] });
	hooks.skipTrackGroups(producer, 1n, 1000n);
	const reader = producer.subscribe({ ranges: [{ start: 0n, end: 1000n, order: "ascending" }] });
	hooks.endTrack(producer, { group: 1001n, frame: 0 });
	hooks.settleTail(producer);
	expect(reader.tryRecvGroup()?.start).toBe(0n);
	await clock.advanceTo(1000);
	hooks.abortTrack(producer, new Error("session closed"));
	expect(reader.tryRecvGroup()?.start).toBe(1000n);
	expect(await reader.recvGroup()).toBeUndefined();
	reader.close();
});

test("readers share a fill of the open tail", async () => {
	const clock = manualTime(0);
	const producer = unfedCopy(Duration.secs(1));
	hooks.startTrack(producer, { start: 0n, resolved: true });
	producer.finishAt({ group: 2001n, frame: 0 });
	const group = hooks.receiveGroup(producer, { start: 2000n, offset: 0, fill: 1000 });
	group.writeFrame(textFrame("x", Timestamp.fromMillis(2000)));
	await clock.advanceTo(1000);
	const next = producer.subscribe({ ranges: [{ start: 2000n }] });
	expect(drainGroups(next)).toEqual([2000n]);
	group.finish();
	next.close();
	producer.close();
});

// A later lookup must revalidate the final stream while an earlier reader can still finish it.
test("a declared tail can expire while open", async () => {
	const clock = manualTime(0);
	const producer = unfedCopy(Duration.secs(1));
	hooks.startTrack(producer, { start: 0n, resolved: true });
	const group = hooks.createEmpty(producer, 2000n);
	group.writeFrame(textFrame("x", Timestamp.fromMillis(2000)));
	const first = producer.subscribe({ ranges: [{ start: 2000n }] });
	const held = first.tryRecvGroup();
	expect(held?.start).toBe(2000n);
	producer.finishAt({ group: 2001n, frame: 0 });
	await clock.advanceTo(1000);
	const next = producer.subscribe({ ranges: [{ start: 2000n }] });
	expect(drainGroups(next)).toEqual([]);
	group.finish();
	expect(await held?.readFrame()).toBeDefined();
	expect(held?.closed.peek()).toBeNull();
	held?.close();
	next.close();
	first.close();
	producer.close();
});

// A group past the max age with nothing feeding the copy stays past it: neither a feed nor a successor
// landing since makes it fresh, so a new read misses it, and the feed may send it again. Mirrors the
// Rust `a_lapsed_group_stays_lapsed`.
test("a lapsed group stays lapsed", async () => {
	for (const restart of ["feed", "successor", "refetched", "resent"] as const) {
		for (const lapsed of [false, true]) {
			for (const open of [false, true]) {
				const label = `${restart}, lapsed=${lapsed}, open=${open}`;
				const clock = manualTime(0);
				const producer = unfedCopy(Duration.secs(1));
				const requests = producer.requests();
				const wait = lapsed ? 1000 : 500;
				await clock.advanceTo(wait);
				const resend = (key: bigint) => hooks.receiveGroup(producer, { start: key, offset: 0 });
				if (restart === "feed" || restart === "resent")
					hooks.startTrack(producer, { start: 0n, resolved: true });
				if (restart === "resent") {
					if (lapsed) landWhole(producer, 1000n, resend(1000n));
					else expect(() => resend(1000n)).toThrow("duplicate group");
				} else if (restart !== "feed") landWhole(producer, restart === "successor" ? 2000n : 1000n);
				const key = restart === "refetched" || restart === "resent" ? 0n : 1000n;
				expect([label, hooks.producerHoldsGroup(producer, key, true)]).toEqual([label, !lapsed]);
				await clock.advanceTo(wait + 1);
				const reader = producer.subscribe({ ranges: [open ? { start: key } : { start: key, end: key }] });
				try {
					expect([label, drainGroups(reader).includes(key)]).toEqual([label, !lapsed]);
					if (lapsed) {
						landWhole(producer, key, resend(key));
						expect([label, drainGroups(reader).includes(key)]).toEqual([label, true]);
					}
				} finally {
					reader.close();
					requests.close();
					producer.close();
				}
			}
		}
	}
});
