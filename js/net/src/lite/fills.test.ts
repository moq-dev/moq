// The rules a lite-07 copy's `RangeFills` settles its fills by. Mirrors the tests in the Rust
// `lite/subscriber/fills.rs`.

import { expect, spyOn, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import { Signal } from "@moq/signals";
import { Producer as BroadcastProducer } from "../broadcast.ts";
import { useManualClock } from "../clock.test-util.ts";
import { defined } from "../defined.test-util.ts";
import { NotFound, StreamCode, StreamError } from "../error.ts";
import { hooks, type Run, staleHole } from "../internal.ts";
import { GRACE, MAX_RUNS } from "../ledger.ts";
import { withMax } from "../subscription.test-util.ts";
import { Tail } from "../tail.ts";
import { Timestamp } from "../time.ts";
import type { FillGroups, Producer } from "../track.ts";
import {
	dropped,
	MAX_DROPPED,
	passing,
	RangeFills,
	type RecoveryHandle,
	type Refused,
	recoveryGaps,
	Stall,
	scoped,
	stale,
} from "./fills.ts";
import { Version } from "./version.ts";

const manual = useManualClock();

test("recovery FIN preserves an OLD the proven tail forgot", () => {
	const tail = new Tail({ proven: true });
	const refused = [{ start: 0n, end: 1n, refusal: passing(new StreamError(StreamCode.Old)) }];
	tail.account(0n, 1n);
	// A descending fill still owes group 0 while waiting on group 1.
	for (let i = 1; i <= MAX_RUNS; i++) {
		const key = BigInt(i * 2);
		tail.account(key, key + 1n);
	}
	expect(tail.accounted(0n, 3n)).toEqual([{ start: 2n, end: 3n }]);
	expect(recoveryGaps(tail, refused, 0n, 3n)).toEqual([{ start: 1n, end: 2n }]);
});

const enc = new TextEncoder();

// A copy whose first group is 4, read from group 0 with no budget, and the fill for 0 to 4 its
// reader asks of it.
async function missing(): Promise<{ broadcast: BroadcastProducer; track: Producer; fill: FillGroups; close(): void }> {
	const broadcast = new BroadcastProducer();
	const track = defined(broadcast.createTrack("video", { maxAge: null }));
	const group = hooks.createEmpty(track, 4n);
	group.writeFrame({ payload: enc.encode("live 4"), timestamp: Timestamp.unscaled(group.start) });
	group.finish();
	const requests = track.requests();
	const reader = track.subscribe(withMax({ ranges: [{ start: 0n }], delay: { max: null }, order: "ascending" }));
	// Reading is what asks.
	void reader
		.ordered()
		.nextGroup()
		.catch(() => undefined);
	const fill = await requests.requestedFill();
	if (!fill) throw new Error("no fill of groups");
	expect([fill.start, fill.end]).toEqual([0n, 4n]);
	return {
		broadcast,
		track,
		fill,
		close() {
			fill.close();
			reader.close();
			requests.close();
			broadcast.close();
		},
	};
}

// Recoveries a test answers by hand.
function recoveries() {
	const opened: {
		groups: Run;
		priority: number;
		finish(refused: Refused[]): void;
		refuse(refused: Refused): void;
		cancelled: boolean;
		reading: boolean;
		readingChanged: Signal<number>;
	}[] = [];
	const recover = (groups: Run, priority: number): RecoveryHandle => {
		let finish!: (refused: Refused[]) => void;
		const done = new Promise<Refused[]>((resolve) => {
			finish = resolve;
		});
		const soFar: Refused[] = [];
		const changed = new Signal(0);
		const refuse = (refused: Refused) => {
			soFar.push(refused);
			changed.update((revision) => revision + 1);
		};
		const entry = {
			groups: { ...groups },
			priority,
			finish,
			refuse,
			cancelled: false,
			reading: false,
			readingChanged: new Signal(0),
		};
		opened.push(entry);
		return {
			groups: () => entry.groups,
			done,
			takeRefused: () => soFar.splice(0),
			changed,
			readingChanged: entry.readingChanged,
			reading: () => entry.reading,
			cancel: () => {
				entry.cancelled = true;
				finish([]);
			},
		};
	};
	return { opened, recover };
}

test("a shared recovery keeps the widest budget including history", async () => {
	using clock = manual();
	for (const max of [Duration.millis(6000), Duration.millis(2000), null]) {
		const broadcast = new BroadcastProducer();
		const track = defined(broadcast.createTrack("video", { maxAge: null }));
		hooks.createEmpty(track, 4n).finish();
		const requests = track.requests();
		const { opened, recover } = recoveries();
		const ages: (number | null)[] = [];
		const fills = new RangeFills(track, Version.DRAFT_07, (groups, priority, age) => {
			ages.push(age);
			return recover(groups, priority);
		});
		const readers = [];
		for (const [end, budget] of [
			[1n, max],
			[3n, Duration.millis(2000)],
		] as const) {
			const reader = track.subscribe(withMax({ ranges: [{ end }], delay: { max: budget }, order: "ascending" }));
			readers.push(reader);
			void reader
				.ordered()
				.nextGroup()
				.catch(() => undefined);
			await clock.advance(Duration.ZERO);
			fills.push(defined(await requests.requestedFill()));
		}
		fills.poll(new Tail(), true);
		expect(fills.ask.maxDelay).toBe(max?.asMillis() ?? null);
		fills.finishFeed();
		fills.poll(new Tail(), true);
		expect(ages).toEqual([max?.asMillis() ?? null]);
		if (max !== null) {
			// Only the early reader still needs the prefix after the other adopts OLD.
			hooks.dropTrackGroups(track, 0n, 4n, staleHole(2000));
			opened[0].refuse({ start: 0n, end: 4n, refusal: stale(new StreamError(StreamCode.Old)) });
			fills.poll(new Tail(), true);
			expect(ages).toEqual([max.asMillis()]);
			await clock.advance(Duration.ZERO);
			fills.poll(new Tail(), true);
			// One as narrow as the verdict settles on it too, wherever its range ends.
			const wider = max.asMillis() > 2000;
			expect(ages).toEqual(wider ? [max.asMillis(), max.asMillis()] : [max.asMillis()]);
			if (wider) expect(opened[1].groups).toEqual({ start: 0n, end: 2n });
			opened[0].finish([{ start: 0n, end: 4n, refusal: stale(new StreamError(StreamCode.Old)) }]);
			await clock.advance(Duration.ZERO);
			fills.poll(new Tail(), true);
			expect(opened).toHaveLength(wider ? 2 : 1);
			if (wider) {
				opened[1].finish([{ ...opened[1].groups, refusal: stale(new StreamError(StreamCode.Old)) }]);
				await clock.advance(Duration.ZERO);
				fills.poll(new Tail(), true);
				fills.poll(new Tail(), true);
				expect(ages).toEqual([6000, 6000]);
			}
		}
		for (const reader of readers) reader.close();
		fills.close();
		requests.close();
		broadcast.close();
	}
});

test("range fills: a fill of more than one group joins the subscription's ranges", async () => {
	const peer = await missing();
	const { opened, recover } = recoveries();
	const fills = new RangeFills(peer.track, Version.DRAFT_07, recover);
	fills.push(peer.fill);
	expect(fills.poll(new Tail(), true)).toBe(true);
	expect(fills.ask.groups).toEqual([{ start: 0n, end: 4n }]);
	// Asked through the subscription alone, and nothing changed since.
	expect(opened).toEqual([]);
	expect(fills.poll(new Tail(), true)).toBe(false);

	fills.close();
	expect(fills.ask.groups).toEqual([]);
	peer.close();
});

// A run no fill owes stays asked for a stream of it still arriving only while someone reads the
// track: once nobody does, the fills ask for nothing, so the subscription they hold can end.
// Mirrors the Rust `a_drained_run_goes_once_nobody_reads`.
test("range fills: a drained run goes once nobody reads", async () => {
	const broadcast = new BroadcastProducer();
	const track = defined(broadcast.createTrack("video", { maxAge: null }));
	const arriving = hooks.createEmpty(track, 0n);
	arriving.writeFrame({ payload: enc.encode("0"), timestamp: Timestamp.unscaled(0n) });
	const reader = track.subscribe(withMax({ ranges: [{ start: 0n }], delay: { max: null } }));
	const { recover } = recoveries();
	const fills = new RangeFills(track, Version.DRAFT_07, recover);
	const tail = new Tail();
	fills.ask = { groups: [{ start: 0n, end: 1n }], priority: 0, order: "ascending" };
	expect(fills.poll(tail, true)).toBe(false);
	expect(fills.isEmpty()).toBe(false);

	// The reader leaving wakes the fills.
	const woken = fills.changed(tail, track.demand());
	reader.close();
	await woken;
	expect(fills.poll(tail, false)).toBe(true);
	expect(fills.isEmpty()).toBe(true);

	fills.close();
	broadcast.close();
});

for (const key of [4n, 5n])
	test(`a live gap cannot expire draining history at ${key}`, async () => {
		using clock = manual();
		const broadcast = new BroadcastProducer();
		const track = defined(broadcast.createTrack("video", { maxAge: null }));
		hooks.createEmpty(track, 6n).finish();
		const requests = track.requests();
		const reader = track.subscribe(withMax({ ranges: [{ end: 3n }], delay: { max: Duration.millis(3000) } }));
		void reader
			.ordered()
			.nextGroup()
			.catch(() => undefined);
		await clock.advance(Duration.ZERO);
		const fills = new RangeFills(track, Version.DRAFT_07, recoveries().recover);
		fills.push(defined(await requests.requestedFill()));
		const arriving = hooks.createEmpty(track, key);
		arriving.writeFrame({ payload: enc.encode("history"), timestamp: Timestamp.unscaled(key) });
		fills.ask = { groups: [{ start: key, end: key + 1n }], priority: 0, order: "ascending", maxDelay: null };
		const tail = new Tail();
		fills.poll(tail, true);
		expect(fills.ask.groups).toHaveLength(key === 4n ? 1 : 2);
		expect(fills.ask.maxDelay).toBeNull();
		fills.poll(tail, true);
		expect(fills.ask.maxDelay).toBeNull();
		arriving.finish();
		await clock.advance(Duration.ZERO);
		fills.poll(tail, true);
		expect(fills.ask.maxDelay).toBe(3000);
		fills.close();
		reader.close();
		requests.close();
		broadcast.close();
	});

test("a draining stream keeps its policy while another run recovers", async () => {
	const peer = await missing();
	const { recover } = recoveries();
	const fills = new RangeFills(peer.track, Version.DRAFT_07, recover);
	const arriving = hooks.createEmpty(peer.track, 5n);
	arriving.writeFrame({ payload: enc.encode("5"), timestamp: Timestamp.unscaled(5n) });
	const draining = { start: 5n, end: 6n };
	const policy = { priority: 7, order: "descending" as const, maxDelay: 3000 };
	fills.ask = { groups: [{ start: 0n, end: 4n }, draining], ...policy };
	fills.push(peer.fill);
	fills.refuse(0n, 4n, scoped(new NotFound("dropped")));
	fills.poll(new Tail(), true);
	expect(fills.recovering).toBe(true);
	expect(fills.ask).toEqual({ groups: [draining], ...policy });
	arriving.finish();
	fills.close();
	peer.close();
});

// TEMPORARY MIGRATION, delete with `Stall`: progress in the tick the grace passes, before its timer's
// callback runs, restarts the grace rather than being overwritten by the expiry.
test("stall: progress as the grace passes restarts it", async () => {
	using clock = manual();
	const tail = new Tail();
	const stall = new Stall(tail);
	// Fires the timer at once, queueing its callback.
	clock.jump(GRACE);
	stall.restart();
	await new Promise<void>((resolve) => setImmediate(resolve));
	expect(stall.poll(tail)).toBe(false);

	await clock.advance(GRACE.saturatingSub(Duration.millis(1)));
	expect(stall.poll(tail)).toBe(false);
	await clock.advance(Duration.millis(1));
	expect(stall.poll(tail)).toBe(true);
	stall.close();
});

test("range fills: a stale drop of asked groups is recovered once, on a subscription of its own", async () => {
	const peer = await missing();
	const { opened, recover } = recoveries();
	const fills = new RangeFills(peer.track, Version.DRAFT_07, recover);
	const tail = new Tail();
	fills.push(peer.fill);
	fills.poll(tail, true);

	fills.refuse(1n, 3n, stale(new StreamError(StreamCode.Old)));
	fills.poll(tail, true);
	expect(opened.map((entry) => entry.groups)).toEqual([{ start: 1n, end: 3n }]);
	// With the fill's priority. The recovered run leaves the subscription, though the rest of the
	// fill's run stays asked: the subscription dropped it for good.
	expect(opened[0]?.priority).toBe(peer.fill.priority);
	expect(fills.ask.groups).toEqual([
		{ start: 0n, end: 1n },
		{ start: 3n, end: 4n },
	]);

	// The recovery delivered nothing, and the next stale drop of the same groups stands.
	opened[0]?.finish([]);
	await yieldNow();
	fills.poll(tail, true);
	fills.refuse(1n, 3n, stale(new StreamError(StreamCode.Old)));
	fills.poll(tail, true);
	expect(opened.length).toBe(1);
	expect(peer.fill.wanted()).toBe(0n);
	defined(peer.fill.accept(0n)).finish();
	fills.poll(tail, true);
	// Refused for this fill, which moves on past them.
	expect(peer.fill.wanted()).toBe(3n);

	fills.close();
	peer.close();
});

// A lite-07 drop is the subscription's alone, so an asked group is recovered as a stale one is;
// a passing refusal, such as a skip's, is answered at once.
test("range fills: a lite-07 drop of asked groups is recovered, and a passing refusal is not", async () => {
	const peer = await missing();
	const { opened, recover } = recoveries();
	const fills = new RangeFills(peer.track, Version.DRAFT_07, recover);
	const tail = new Tail();
	fills.push(peer.fill);
	fills.poll(tail, true);

	fills.refuse(1n, 2n, scoped(new NotFound("group 1")));
	fills.refuse(2n, 3n, passing(new NotFound("group 2")));
	fills.poll(tail, true);
	expect(opened.map((entry) => entry.groups)).toEqual([{ start: 1n, end: 2n }]);

	fills.close();
	peer.close();
});

// The subscription holds its FIN while the fills are not empty, so a recovery ending after the
// ask emptied still reports the change.
test("range fills: the last recovery finishing reports the fills empty", async () => {
	const peer = await missing();
	const { opened, recover } = recoveries();
	const fills = new RangeFills(peer.track, Version.DRAFT_07, recover);
	const tail = new Tail();
	fills.push(peer.fill);
	fills.poll(tail, true);
	fills.refuse(1n, 3n, stale(new StreamError(StreamCode.Old)));
	fills.poll(tail, true);
	const recovery = opened[0];
	if (!recovery) throw new Error("no recovery");

	// Every group arrives while a stream of the recovery is still read, which keeps it.
	recovery.reading = true;
	for (let key = peer.fill.wanted(); key !== undefined; key = peer.fill.wanted())
		defined(peer.fill.accept(key)).finish();
	expect(fills.poll(tail, true)).toBe(true);
	expect(fills.ask.groups).toEqual([]);
	expect(fills.isEmpty()).toBe(false);

	// The ask stays empty as the recovery ends.
	recovery.reading = false;
	recovery.finish([]);
	await yieldNow();
	expect(fills.poll(tail, true)).toBe(true);
	expect(fills.isEmpty()).toBe(true);
	expect(fills.poll(tail, true)).toBe(false);

	fills.close();
	peer.close();
});

// A recovery that ends before the fill reaches its groups still answers them once it does, with
// the publisher's own verdict: a group it never had is recorded, so no reader asks for it again.
test("range fills: a recovery's refusals stand until the fill reaches them", async () => {
	const peer = await missing();
	const { opened, recover } = recoveries();
	const fills = new RangeFills(peer.track, Version.DRAFT_07, recover);
	const tail = new Tail();
	fills.push(peer.fill);
	fills.poll(tail, true);
	tail.account(1n, 3n);
	fills.refuse(1n, 3n, stale(new StreamError(StreamCode.Old)));
	fills.poll(tail, true);
	opened[0]?.finish([{ start: 1n, end: 3n, refusal: dropped(new StreamError(StreamCode.NotFound)) }]);
	await yieldNow();
	fills.poll(tail, true);
	// The fill still waits on group 0.
	expect(peer.fill.wanted()).toBe(0n);

	defined(peer.fill.accept(0n)).finish();
	fills.poll(tail, true);
	expect(peer.fill.wanted()).toBe(3n);
	// Recorded as lost: a later reader is told so rather than waiting on them.
	// From time 0, which names group 0 whatever is held: a time start of 1 would look up whether a
	// group between 0 and 4 contains it, as the Rust tests' `missed` notes.
	const later = peer.track.subscribe(
		withMax({
			ranges: [{ start: 0n }],
			delay: { max: null },
			order: "ascending",
		}),
	);
	const drops: bigint[][] = [];
	for (let next = hooks.tryRecvGroup(later, true); next.kind !== "idle"; next = hooks.tryRecvGroup(later, true)) {
		if (next.kind === "drop") drops.push([next.start, next.end]);
	}
	expect(drops).toEqual([[1n, 3n]]);

	later.close();
	fills.close();
	peer.close();
});

// The serve loop waits on the fills once per tail change, so a wait that loses keeps nothing
// registered: a stalled fill under a busy live edge would otherwise grow without bound.
test("range fills: a lost wait releases what it listened to", async () => {
	const peer = await missing();
	const { recover } = recoveries();
	const fills = new RangeFills(peer.track, Version.DRAFT_07, recover);
	const tail = new Tail();
	fills.push(peer.fill);
	fills.poll(tail, true);
	fills.refuse(1n, 3n, stale(new StreamError(StreamCode.Old)));
	fills.poll(tail, true);
	// The parked reader registers again for what the setup woke it with.
	await yieldNow();

	// Count the change listeners every signal still holds.
	const original = Signal.prototype.changed;
	const awaited = original as (this: Signal<unknown>) => Promise<unknown>;
	const listened = original as (this: Signal<unknown>, fn: (value: unknown) => void) => () => void;
	let live = 0;
	const changed = spyOn(Signal.prototype, "changed").mockImplementation(function (
		this: Signal<unknown>,
		fn?: (value: unknown) => void,
	) {
		live++;
		if (!fn) return awaited.call(this).finally(() => live--);
		let held = true;
		const release = () => {
			if (held) live--;
			held = false;
		};
		const dispose = listened.call(this, (value: unknown) => {
			release();
			fn(value);
		});
		return () => {
			release();
			dispose();
		};
	} as typeof original);
	try {
		// Woken by the tail each time, as live groups arriving wake the serve loop.
		for (let key = 10n; key < 110n; key++) {
			const wait = fills.changed(tail, peer.track.demand());
			tail.account(key, key + 1n);
			await wait;
		}
		expect(live).toBe(0);
	} finally {
		changed.mockRestore();
	}

	fills.close();
	peer.close();
});

test("range fills: a range start past the asked groups refuses only the fills owing them now", async () => {
	const peer = await missing();
	const { opened, recover } = recoveries();
	const fills = new RangeFills(peer.track, Version.DRAFT_07, recover);
	const tail = new Tail();
	fills.push(peer.fill);
	fills.poll(tail, true);

	// The range for 0 to 4 started at 2.
	fills.skip({ start: 0n, end: 4n }, 0n, 2n);
	fills.poll(tail, true);
	expect(peer.fill.wanted()).toBe(2n);
	expect(opened).toEqual([]);

	// Nothing recorded: the track still holds no verdict on groups 0 and 1, so a later reader asks
	// for them again.
	const requests = peer.track.requests();
	const later = peer.track.subscribe(
		withMax({
			ranges: [{ start: 0n }],
			delay: { max: null },
			order: "ascending",
		}),
	);
	void later
		.ordered()
		.nextGroup()
		.catch(() => undefined);
	const again = await requests.requestedFill();
	expect(again?.wanted()).toBe(0n);

	again?.close();
	later.close();
	requests.close();
	fills.close();
	peer.close();
});

// As in Rust: a group the subscription delivered, recovered once and evicted again before its
// reader took it, is recovered again rather than refused, since a key a reader is owed is never
// lost to the cache.
test("range fills: an accounted group evicted again is recovered again", async () => {
	const peer = await missing();
	const { opened, recover } = recoveries();
	const fills = new RangeFills(peer.track, Version.DRAFT_07, recover);
	const tail = new Tail();
	tail.account(1n, 2n);
	fills.push(peer.fill);
	fills.poll(tail, true);
	expect(opened.map((entry) => entry.groups)).toEqual([{ start: 1n, end: 2n }]);
	// The recovery delivered group 1, which the cache evicted again before the reader took it.
	opened[0]?.finish([]);
	await Promise.resolve();
	fills.poll(tail, true);
	fills.poll(tail, true);
	expect(opened.map((entry) => entry.groups)).toEqual([
		{ start: 1n, end: 2n },
		{ start: 1n, end: 2n },
	]);

	fills.close();
	peer.close();
});

// A recovery that lands answers its fill there and then, so the cache evicting the group before the next
// poll asks for nothing more: the reader asks again once it gets there. Rust answers a fill as it is
// next polled, and so needs its `RangeFills::lapse` not to recover the group forever.
test("range fills: a recovered group evicted before the next poll is not recovered again", async () => {
	using clock = manual();
	const peer = await missing();
	const { opened, recover } = recoveries();
	const fills = new RangeFills(peer.track, Version.DRAFT_07, recover);
	const tail = new Tail();
	tail.account(1n, 2n);
	fills.push(peer.fill);
	fills.poll(tail, true);
	expect(opened.map((entry) => entry.groups)).toEqual([{ start: 1n, end: 2n }]);
	const landed = hooks.createEmpty(peer.track, 1n);
	landed.writeFrame({ payload: enc.encode("1"), timestamp: Timestamp.unscaled(1n) });
	landed.finish();
	opened[0]?.finish([]);
	await clock.advance(Duration.secs(60));
	expect(hooks.producerHoldsGroup(peer.track, 1n, true)).toBe(false);
	for (let i = 0; i < 4; i++) fills.poll(tail, true);
	expect(opened).toHaveLength(1);
	expect(fills.ask.groups).not.toContainEqual({ start: 1n, end: 2n });

	fills.close();
	peer.close();
});

// A group the subscription already accounted for is recovered even when the run owing it starts
// with keys the subscription will not deliver: a refusal answers only its own keys.
test("range fills: an accounted group past a refused run is recovered", async () => {
	const peer = await missing();
	const { opened, recover } = recoveries();
	const fills = new RangeFills(peer.track, Version.DRAFT_07, recover);
	const tail = new Tail();
	tail.account(0n, 4n);
	fills.push(peer.fill);
	// The subscription's range starts past group 0.
	fills.skip({ start: 0n, end: 4n }, 0n, 1n);
	fills.poll(tail, true);
	expect(opened.map((entry) => entry.groups)).toEqual([{ start: 1n, end: 4n }]);

	fills.close();
	peer.close();
});

// A recovery opened on the first poll that holds its fill asks with that fill's priority, not the
// empty ask's lowest.
test("range fills: a recovery the first poll opens asks with the fill's priority", async () => {
	const peer = await missing();
	const { opened, recover } = recoveries();
	const fills = new RangeFills(peer.track, Version.DRAFT_07, recover);
	const tail = new Tail();
	// The subscription accounted for groups 1 and 2 before the fill arrived.
	tail.account(1n, 3n);
	fills.push(peer.fill);
	fills.poll(tail, true);
	expect(opened.map((entry) => entry.groups)).toEqual([{ start: 1n, end: 3n }]);
	expect(opened[0]?.priority).toBe(peer.fill.priority);

	fills.close();
	peer.close();
});

// A refusal the source did not name lost answers only the fills owing it then, so a later fill
// for the same groups asks again rather than being refused by it.
test("range fills: a passing refusal ends with the fills it answered", async () => {
	const peer = await missing();
	const { opened, recover } = recoveries();
	const fills = new RangeFills(peer.track, Version.DRAFT_07, recover);
	const tail = new Tail();
	fills.push(peer.fill);
	fills.poll(tail, true);
	fills.refuse(1n, 3n, stale(new StreamError(StreamCode.Old)));
	fills.poll(tail, true);
	opened[0]?.finish([{ start: 1n, end: 3n, refusal: passing(new StreamError(StreamCode.Cancel)) }]);
	await yieldNow();
	defined(peer.fill.accept(0n)).finish();
	fills.poll(tail, true);
	expect(peer.fill.wanted()).toBe(3n);
	peer.fill.close();
	fills.poll(tail, true);

	const requests = peer.track.requests();
	// From time 0, which names group 0 whatever is held, so it asks for group 1 on rather than
	// looking up where time 1 falls.
	const later = peer.track.subscribe(
		withMax({
			ranges: [{ start: 0n }],
			delay: { max: null },
			order: "ascending",
		}),
	);
	// Reading past group 0 is what asks.
	const reading = later.ordered();
	void reading
		.nextGroup()
		.then(() => reading.nextGroup())
		.catch(() => undefined);
	const again = await requests.requestedFill();
	if (!again) throw new Error("no fill of groups");
	fills.push(again);
	fills.poll(tail, true);
	expect(again.wanted()).toBe(1n);

	again.close();
	later.close();
	requests.close();
	fills.close();
	peer.close();
});

// A recovery still out answers the fills owing what it already refused, rather than holding them
// until its other streams finish.
test("range fills: a recovery's refusal answers before it is over", async () => {
	const peer = await missing();
	const { opened, recover } = recoveries();
	const fills = new RangeFills(peer.track, Version.DRAFT_07, recover);
	const tail = new Tail();
	fills.push(peer.fill);
	fills.poll(tail, true);
	fills.refuse(1n, 3n, stale(new StreamError(StreamCode.Old)));
	fills.poll(tail, true);
	defined(peer.fill.accept(0n)).finish();
	fills.poll(tail, true);
	expect(peer.fill.wanted()).toBe(1n);

	// Group 1 is refused while group 2's stream is still out.
	const woken = fills.changed(tail, peer.track.demand());
	opened[0]?.refuse({ start: 1n, end: 2n, refusal: dropped(new StreamError(StreamCode.NotFound)) });
	await woken;
	fills.poll(tail, true);
	expect(peer.fill.wanted()).toBe(2n);

	fills.close();
	peer.close();
});

// A recovery still out hands each refusal over once: after the fills owing it end, a later fill for
// the same groups asks again rather than reading it back while the recovery reads another stream.
test("range fills: a recovery's refusal is taken once", async () => {
	const peer = await missing();
	const { opened, recover } = recoveries();
	const fills = new RangeFills(peer.track, Version.DRAFT_07, recover);
	const tail = new Tail();
	fills.push(peer.fill);
	fills.poll(tail, true);
	fills.refuse(1n, 3n, stale(new StreamError(StreamCode.Old)));
	fills.poll(tail, true);
	const recovery = opened[0];
	if (!recovery) throw new Error("no recovery");
	// Still reading another of its streams, so it stays out with no fill owing it.
	recovery.reading = true;
	defined(peer.fill.accept(0n)).finish();
	recovery.refuse({ start: 1n, end: 2n, refusal: passing(new StreamError(StreamCode.Cancel)) });
	fills.poll(tail, true);
	expect(peer.fill.wanted()).toBe(2n);
	peer.fill.close();
	fills.poll(tail, true);
	expect(fills.recovering).toBe(true);

	const requests = peer.track.requests();
	// From time 0, which names group 0 whatever is held, so it asks for group 1 on rather than
	// looking up where time 1 falls.
	const later = peer.track.subscribe(
		withMax({
			ranges: [{ start: 0n }],
			delay: { max: null },
			order: "ascending",
		}),
	);
	// Reading past group 0 is what asks.
	const reading = later.ordered();
	void reading
		.nextGroup()
		.then(() => reading.nextGroup())
		.catch(() => undefined);
	const again = await requests.requestedFill();
	if (!again) throw new Error("no fill of groups");
	fills.push(again);
	fills.poll(tail, true);
	expect(again.wanted()).toBe(1n);
	// Asked again, rather than left to the recovery's other streams.
	expect(fills.ask.groups.some((run) => run.start <= 1n && 1n < run.end)).toBe(true);

	again.close();
	later.close();
	requests.close();
	fills.close();
	peer.close();
});

// A recovery ending leaves a later one's coverage of groups it released intact, so those groups
// stay off the copy's subscription while the later one asks for them.
test("range fills: an older recovery ending keeps a newer one's coverage", async () => {
	const peer = await missing();
	const { opened, recover } = recoveries();
	const fills = new RangeFills(peer.track, Version.DRAFT_07, recover);
	const tail = new Tail();
	fills.push(peer.fill);
	fills.poll(tail, true);
	fills.refuse(1n, 3n, stale(new StreamError(StreamCode.Old)));
	fills.poll(tail, true);
	const older = opened[0];
	if (!older) throw new Error("no recovery");
	// It refuses group 1 and keeps reading group 2, past the fill.
	older.reading = true;
	defined(peer.fill.accept(0n)).finish();
	older.refuse({ start: 1n, end: 2n, refusal: passing(new StreamError(StreamCode.Cancel)) });
	fills.poll(tail, true);
	peer.fill.close();
	fills.poll(tail, true);

	// A later fill finds group 1 accounted for on the subscription, so a newer recovery asks for it.
	tail.account(1n, 2n);
	const requests = peer.track.requests();
	// From time 0, which names group 0 whatever is held, so it asks for group 1 on rather than
	// looking up where time 1 falls.
	const later = peer.track.subscribe(
		withMax({
			ranges: [{ start: 0n }],
			delay: { max: null },
			order: "ascending",
		}),
	);
	// Reading past group 0 is what asks.
	const reading = later.ordered();
	void reading
		.nextGroup()
		.then(() => reading.nextGroup())
		.catch(() => undefined);
	const again = await requests.requestedFill();
	if (!again) throw new Error("no fill of groups");
	fills.push(again);
	fills.poll(tail, true);
	expect(opened.map((entry) => entry.groups)).toEqual([
		{ start: 1n, end: 3n },
		{ start: 1n, end: 2n },
	]);

	// The older one ends first.
	older.reading = false;
	older.finish([]);
	await yieldNow();
	fills.poll(tail, true);
	expect(fills.ask.groups.some((run) => run.start <= 1n && 1n < run.end)).toBe(false);

	again.close();
	later.close();
	requests.close();
	fills.close();
	peer.close();
});

// The subscription repeating a stale drop, under a later update, of groups a recovery still asks
// for refuses nothing: the fill waits on the recovery's answer.
test("range fills: a stale drop repeated during its recovery waits on it", async () => {
	const peer = await missing();
	const { recover } = recoveries();
	const fills = new RangeFills(peer.track, Version.DRAFT_07, recover);
	const tail = new Tail();
	fills.push(peer.fill);
	fills.poll(tail, true);
	fills.refuse(1n, 3n, stale(new StreamError(StreamCode.Old)));
	fills.poll(tail, true);
	fills.refuse(1n, 3n, stale(new StreamError(StreamCode.Old)));
	fills.poll(tail, true);
	defined(peer.fill.accept(0n)).finish();
	fills.poll(tail, true);
	expect(peer.fill.wanted()).toBe(1n);

	fills.close();
	peer.close();
});

// A recovery kept only for a stream still being read wakes the fills once that stream ends, so
// they cancel it rather than sleep on it.
test("range fills: a recovery's stream ending wakes the fills", async () => {
	const peer = await missing();
	const { opened, recover } = recoveries();
	const fills = new RangeFills(peer.track, Version.DRAFT_07, recover);
	const tail = new Tail();
	fills.push(peer.fill);
	fills.poll(tail, true);
	fills.refuse(1n, 3n, stale(new StreamError(StreamCode.Old)));
	fills.poll(tail, true);
	const recovery = opened[0];
	if (!recovery) throw new Error("no recovery");
	recovery.reading = true;
	peer.fill.close();
	fills.poll(tail, true);
	expect(recovery.cancelled).toBe(false);

	const wait = fills.changed(tail, peer.track.demand()).then(() => true);
	recovery.reading = false;
	recovery.readingChanged.update((revision) => revision + 1);
	const idle = (async () => {
		for (let i = 0; i < 10; i++) await yieldNow();
		return false;
	})();
	expect(await Promise.race([wait, idle])).toBe(true);
	fills.poll(tail, true);
	expect(recovery.cancelled).toBe(true);

	fills.close();
	peer.close();
});

/** `count` separate groups from group 1, with one between each two. */
const alternating = (count: number): Run[] =>
	Array.from({ length: count }, (_, i) => ({ start: BigInt(2 * i + 1), end: BigInt(2 * i + 2) }));

// A copy holding group `edge` alone, and the fills of `ranges` its readers ask of it.
async function filling(ranges: { start: bigint; end?: bigint }[], edge = 100n) {
	const broadcast = new BroadcastProducer();
	const track = defined(broadcast.createTrack("video", { maxAge: null }));
	hooks.createEmpty(track, edge).finish();
	const requests = track.requests();
	const readers: { close(): void }[] = [];
	const fills: FillGroups[] = [];
	for (const range of ranges) {
		const reader = track.subscribe(withMax({ ranges: [range], delay: { max: null }, order: "ascending" }));
		readers.push(reader);
		void reader
			.ordered()
			.nextGroup()
			.catch(() => undefined);
		fills.push(defined(await requests.requestedFill()));
	}
	return {
		track,
		fills,
		close() {
			for (const fill of fills) fill.close();
			for (const reader of readers) reader.close();
			requests.close();
			broadcast.close();
		},
	};
}

test("range fills: a cancelled recovery gives its place to the drops waiting", async () => {
	const peer = await filling([{ start: 0n }]);
	const { opened, recover } = recoveries();
	const fills = new RangeFills(peer.track, Version.DRAFT_07, recover);
	const tail = new Tail({ proven: true });
	fills.push(peer.fills[0]);
	fills.poll(tail, true);
	const runs = alternating(MAX_DROPPED + 2);
	for (const { start, end } of runs) fills.refuse(start, end, scoped(new NotFound("dropped")));
	fills.poll(tail, true);
	expect(opened.map(({ groups }) => groups)).toEqual(runs.slice(0, MAX_DROPPED));
	// Those waiting stay off the subscription, which dropped them for good.
	for (const { start } of runs)
		expect(fills.ask.groups.some((run) => run.start <= start && start < run.end)).toBe(false);

	// Group 1 landed another way, so its recovery is owed nothing.
	defined(peer.fills[0].accept(1n)).finish();
	fills.poll(tail, true);
	expect(opened[0].cancelled).toBe(true);
	await fills.changed(tail, peer.track.demand());
	fills.poll(tail, true);
	expect(opened.map(({ groups }) => groups)).toEqual(runs.slice(0, MAX_DROPPED + 1));
	fills.close();
	peer.close();
});

test("range fills: dropped groups only declared skips part share one recovery", async () => {
	const broadcast = new BroadcastProducer();
	const track = defined(broadcast.createTrack("video", { maxAge: null }));
	hooks.createEmpty(track, 200n).finish();
	// Far more expired groups than may be recovered at once, each a key apart, the last past keys
	// nobody accounts for.
	const runs = alternating(10 * MAX_DROPPED);
	const last = defined(runs.at(-1));
	hooks.skipTrackGroups(track, 0n, 1n);
	for (const { end } of runs.slice(0, -1)) hooks.skipTrackGroups(track, end, end + 1n);
	const requests = track.requests();
	const reader = track.subscribe(withMax({ ranges: [{ start: 0n }], delay: { max: null }, order: "ascending" }));
	void reader
		.ordered()
		.nextGroup()
		.catch(() => undefined);
	const { opened, recover } = recoveries();
	const fills = new RangeFills(track, Version.DRAFT_07, recover);
	const held: FillGroups[] = [];
	for (const _ of runs) {
		held.push(defined(await requests.requestedFill()));
		fills.push(defined(held.at(-1)));
	}
	const tail = new Tail({ proven: true });
	fills.poll(tail, true);
	expect(fills.ask.groups).toEqual([{ start: 1n, end: 200n }]);

	const apart = { start: last.end + 5n, end: last.end + 6n };
	for (const { start, end } of [...runs, apart]) fills.refuse(start, end, scoped(new NotFound("dropped")));
	fills.poll(tail, true);
	expect(opened.map(({ groups }) => groups)).toEqual([{ start: 1n, end: last.end }, apart]);

	// Its refusals answer every group it spans.
	for (const { start, end } of runs) opened[0].refuse({ start, end, refusal: passing(new NotFound("gone")) });
	fills.poll(tail, true);
	expect(runs.filter(({ start }) => held.some((fill) => fill.isWanted(start)))).toEqual([]);
	expect(held.some((fill) => fill.isWanted(apart.start))).toBe(true);
	expect(opened).toHaveLength(2);
	fills.close();
	reader.close();
	requests.close();
	broadcast.close();
});

test("range fills: skips the track forgets meanwhile still join what they part", async () => {
	const broadcast = new BroadcastProducer();
	const track = defined(broadcast.createTrack("video", { maxAge: null }));
	// More skips and drops than a track remembers, together.
	const runs = alternating(600);
	const end = defined(runs.at(-1)).end;
	hooks.createEmpty(track, end + 1n).finish();
	hooks.skipTrackGroups(track, 0n, 1n);
	for (const run of runs) hooks.skipTrackGroups(track, run.end, run.end + 1n);
	const requests = track.requests();
	const reader = track.subscribe(withMax({ ranges: [{ start: 0n }], delay: { max: null }, order: "ascending" }));
	void reader
		.ordered()
		.nextGroup()
		.catch(() => undefined);
	const { opened, recover } = recoveries();
	const fills = new RangeFills(track, Version.DRAFT_07, recover);
	for (const _ of runs) fills.push(defined(await requests.requestedFill()));
	const tail = new Tail({ proven: true });
	fills.poll(tail, true);
	expect(fills.ask.groups).toEqual([{ start: 1n, end }]);

	const owed = runs.slice(0, 100);
	for (const run of runs.slice(owed.length)) hooks.dropTrackGroups(track, run.start, run.end, { reason: "drop" });
	expect(hooks.skippedOn(track, 2n, 3n)).toEqual([]);
	for (const run of owed) fills.refuse(run.start, run.end, scoped(new NotFound("dropped")));
	fills.poll(tail, true);
	expect(opened.map(({ groups }) => groups)).toEqual([{ start: 1n, end: defined(owed.at(-1)).end }]);
	fills.close();
	reader.close();
	requests.close();
	broadcast.close();
});

test("range fills: a recovery dropping separate stale groups opens a bounded number more", async () => {
	const peer = await filling([{ start: 0n }]);
	const { opened, recover } = recoveries();
	const fills = new RangeFills(peer.track, Version.DRAFT_07, recover);
	const tail = new Tail({ proven: true });
	fills.push(peer.fills[0]);
	fills.finishFeed();
	fills.poll(tail, true);
	expect(opened.map(({ groups }) => groups)).toEqual([{ start: 0n, end: 100n }]);
	const old = alternating(20);
	for (const { start, end } of old) opened[0].refuse({ start, end, refusal: stale(new StreamError(StreamCode.Old)) });
	for (let pass = 0; pass < 3; pass++) fills.poll(tail, true);
	expect(opened.slice(1).map(({ groups }) => groups)).toEqual(old.slice(0, MAX_DROPPED));
	opened[1].finish([{ ...old[0], refusal: passing(new NotFound("gone")) }]);
	await yieldNow();
	fills.poll(tail, true);
	expect(opened.slice(1).map(({ groups }) => groups)).toEqual(old.slice(0, MAX_DROPPED + 1));
	fills.close();
	peer.close();
});

test("range fills: groups dropped before the feed ended stay capped after it", async () => {
	const peer = await filling([{ start: 0n }]);
	const { opened, recover } = recoveries();
	const fills = new RangeFills(peer.track, Version.DRAFT_07, recover);
	const tail = new Tail({ proven: true });
	fills.push(peer.fills[0]);
	fills.poll(tail, true);
	const runs = alternating(20);
	for (const { start, end } of runs) {
		tail.drop(start, end, StreamCode.Cancel);
		fills.refuse(start, end, scoped(new NotFound("dropped")));
	}
	fills.poll(tail, true);
	for (let next = 0; next < runs.length; next++) {
		opened[next].finish([{ ...opened[next].groups, refusal: passing(new NotFound("gone")) }]);
		await yieldNow();
		fills.poll(tail, true);
	}
	expect(opened.map(({ groups }) => groups)).toEqual(runs);
	// The groups between are dropped too, separate as the reader still waits on group 0, and the feed ends.
	const between = runs.map(({ end }) => ({ start: end, end: end + 1n }));
	for (const { start, end } of between) tail.drop(start, end, StreamCode.Cancel);
	fills.finishFeed();
	for (let pass = 0; pass < 3; pass++) fills.poll(tail, true);
	// Beside those nobody dropped, which are asked for at once.
	const again = opened.slice(runs.length).filter(({ groups }) => groups.start > 0n && groups.end <= 41n);
	expect(again.map(({ groups }) => groups)).toEqual(between.slice(0, MAX_DROPPED));
	fills.close();
	peer.close();
});

test("range fills: the groups between more drops than the ledger remembers stay capped", async () => {
	const count = MAX_RUNS + 100;
	const peer = await filling([{ start: 0n }], BigInt(2 * count + 1));
	const { opened, recover } = recoveries();
	const fills = new RangeFills(peer.track, Version.DRAFT_07, recover);
	const tail = new Tail({ proven: true });
	fills.push(peer.fills[0]);
	fills.poll(tail, true);
	for (const { start, end } of alternating(count)) {
		tail.drop(start, end, StreamCode.Cancel);
		fills.refuse(start, end, scoped(new NotFound("dropped")));
	}
	// The tail forgot which of the oldest it was told of, so it takes them all for spent.
	expect(tail.spent(0n, 1n)).toEqual([{ start: 0n, end: 1n }]);
	fills.poll(tail, true);
	expect(opened).toHaveLength(MAX_DROPPED);
	fills.close();
	peer.close();
});

// Only what a publisher gives up waits for a place: a reader's fill never waits on another's.
for (const [name, version] of [
	["before lite-07", Version.DRAFT_06],
	["after a lite-07 feed ends", Version.DRAFT_07],
	["of evicted history on a live lite-07 feed", Version.DRAFT_07],
] as const) {
	test(`range fills: every fill is asked for at once ${name}`, async () => {
		const ranges = Array.from({ length: 3 * MAX_DROPPED }, (_, i) => ({
			start: BigInt(4 * i),
			end: BigInt(4 * i),
		}));
		const peer = await filling(ranges);
		const { opened, recover } = recoveries();
		const fills = new RangeFills(peer.track, version, recover);
		const tail = new Tail({ proven: version === Version.DRAFT_07 });
		// The feed delivered them all, and the cache let them go.
		if (name.startsWith("of evicted")) tail.account(0n, 100n);
		else fills.finishFeed();
		for (const fill of peer.fills) fills.push(fill);
		fills.poll(tail, true);
		expect(opened).toHaveLength(ranges.length);
		fills.close();
		peer.close();
	});
}
