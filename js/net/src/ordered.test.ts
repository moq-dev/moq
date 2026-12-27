// What an ordered read returns from nextItem: groups in key order, and a gap for every group it gives up on.
// Ports the Rust `track::Ordered` item tests, so both read the same.
import { expect, spyOn, test } from "bun:test";
import { Duration, now, sleep } from "@moq/clock";
import type { Manual } from "@moq/clock/test";
import { Signal } from "@moq/signals";
import { DEFAULT_EXPIRY } from "./cache.ts";
import { useManualClock } from "./clock.test-util.ts";
import { DropSet } from "./drops.ts";
import { ProtocolViolation, Skipped, StreamCode, StreamError } from "./error.ts";
import { hooks, staleHole } from "./internal.ts";
import { MAX_RUNS } from "./ledger.ts";
import { settlesWithin, textFrame } from "./mock.ts";
import { LATEST, superseding, withMax } from "./subscription.test-util.ts";
import { Timescale, Timestamp } from "./time.ts";
import { type Ordered, Producer as TrackProducer } from "./track.ts";

// A session-fed copy owes holes; an in-process producer does not.
function receivedTrack() {
	const producer = new TrackProducer("test", { maxAge: null });
	hooks.receiveTrack(producer);
	return producer;
}

// A session-fed copy whose wire reports no anchors, so it places a live join from the groups it
// holds, as the Rust `received_producer` does.
function unanchoredTrack() {
	const producer = receivedTrack();
	hooks.dropAnchors(producer);
	return producer;
}

// A finished one-frame group, presenting at its key in milliseconds on a timed track.
function put(producer: TrackProducer, key: bigint, timed = true) {
	const group = hooks.createEmpty(producer, key);
	group.writeFrame(textFrame("x", timed ? Timestamp.fromMillis(Number(key)) : Timestamp.unscaled(key)));
	group.finish();
}

// A finished one-frame group a received copy fetched, which marks no live edge. Mirrors the Rust
// `write_fetched`.
function putFetched(producer: TrackProducer, key: bigint) {
	const group = hooks.createFetched(producer, key);
	group.writeFrame(textFrame("x", Timestamp.unscaled(key)));
	group.finish();
}

function drop(producer: TrackProducer, start: bigint, end: bigint) {
	hooks.dropTrackGroups(producer, start, end, { reason: "drop" });
}

const NAMES: Record<number, string> = {
	[StreamCode.DeliveryTimeout]: "delivery timeout",
	[StreamCode.Old]: "old",
	[StreamCode.NotFound]: "not found",
};

// What an ordered read returns until it would wait, as `group 2` or `gap 1..2 (old)`.
function items(ordered: Ordered): string[] {
	const out: string[] = [];
	for (;;) {
		if (out.length > 20) throw new Error(`no end to the items: ${out.join(", ")}`);
		const item = ordered.tryNextItem();
		if (!item) return out;
		if (item.kind === "group") {
			out.push(`group ${item.group.start}`);
			item.group.close();
		} else {
			const code = item.error instanceof StreamError ? item.error.code : -1;
			out.push(`gap ${item.start}..${item.end} (${NAMES[code] ?? item.error.message})`);
		}
	}
}

const manual = useManualClock();

function withClock(fn: (clock: Manual) => void) {
	fn(manual());
}

test("an ordered read reports what it gives up, in key order, but no skip", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const ordered = producer.subscribe(withMax({ delay: { max: null } })).ordered();
	put(producer, 0n);
	put(producer, 3n);
	drop(producer, 1n, 3n);
	hooks.skipTrackGroups(producer, 4n, 6n);
	put(producer, 6n);
	expect(items(ordered)).toEqual(["group 0", "gap 1..3 (not found)", "group 3", "group 6"]);

	// A group handed out and then dropped is never reported again.
	const cut = hooks.createEmpty(producer, 7n);
	const read = ordered.tryNextItem();
	expect(read?.group?.start).toBe(7n);
	drop(producer, 7n, 8n);
	hooks.abortGroup(cut, new StreamError(StreamCode.Cancel));
	expect(items(ordered)).toEqual([]);
});

test("nextGroup and tryNextGroup pass the gaps nextItem reports", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const ordered = producer.subscribe(withMax({ delay: { max: null } })).ordered();
	put(producer, 0n);
	drop(producer, 1n, 2n);
	put(producer, 2n);
	drop(producer, 3n, 4n);
	put(producer, 4n);
	expect((await ordered.nextGroup())?.start).toBe(0n);
	expect(ordered.tryNextGroup()?.start).toBe(2n);
	expect(ordered.tryNextItem()).toMatchObject({ kind: "gap", start: 3n, end: 4n });
	expect((await ordered.nextGroup())?.start).toBe(4n);
});

test("keys below where a session's feed starts are no gap unless a fill owed them", () => {
	const producer = receivedTrack();
	hooks.startTrack(producer, { start: 10n });
	const ordered = producer.subscribe(withMax({ delay: { max: null } })).ordered();
	// Group 0 comes from history, as a fill would bring it; the feed owes nothing below 10.
	put(producer, 0n, false);
	put(producer, 10n, false);
	expect(items(ordered)).toEqual(["group 0", "group 10"]);
});

test("a read waits on a START pending at no floor rather than hand out the first arrival", () => {
	const producer = receivedTrack();
	hooks.startTrack(producer, {});
	const ordered = producer.subscribe(withMax({ delay: { max: null } })).ordered();
	// Groups arrive newest first, so the feed may start below the first to arrive.
	put(producer, 1n, false);
	expect(items(ordered)).toEqual([]);
	hooks.startTrack(producer, { start: 0n });
	expect(items(ordered)).toEqual([]);
	put(producer, 0n, false);
	expect(items(ordered)).toEqual(["group 0", "group 1"]);
});

test("a group held behind a gap is not returned once the reader closes", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const ordered = producer.subscribe(withMax({ delay: { max: null } })).ordered();
	put(producer, 0n);
	drop(producer, 1n, 2n);
	put(producer, 2n);
	expect(ordered.tryNextItem()?.group?.start).toBe(0n);
	expect(ordered.tryNextItem()).toMatchObject({ kind: "gap", start: 1n, end: 2n });
	ordered.close();
	expect(ordered.tryNextItem()).toBeUndefined();
});

test("a key passed under a stale verdict that does not settle this reader is still a gap", () =>
	withClock((clock) => {
		const producer = unanchoredTrack();
		const ordered = producer.subscribe(withMax({ delay: { max: Duration.millis(50) } })).ordered();
		put(producer, 0n, false);
		expect(items(ordered)).toEqual(["group 0"]);
		// The feed gave key 1 up under a 10 ms budget, which binds no reader waiting 50 ms.
		hooks.dropTrackGroups(producer, 1n, 2n, staleHole(10));
		put(producer, 2n, false);
		clock.jump(Duration.millis(60));
		put(producer, 3n, false);
		expect(items(ordered)).toEqual(["gap 1..2 (old)", "group 2", "group 3"]);
	}));

test("a key a local track never produced is no gap", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const ordered = producer.subscribe(withMax({ delay: { max: Duration.secs(1) } })).ordered();
	put(producer, 0n);
	put(producer, 2n);
	expect(items(ordered)).toEqual(["group 0", "group 2"]);
});

test("a gap waits behind what is owed below it, and goes out before the end", () =>
	withClock(() => {
		const producer = receivedTrack();
		const ordered = producer.subscribe(withMax({ delay: { max: null } })).ordered();
		put(producer, 0n, false);
		put(producer, 2n, false);
		drop(producer, 4n, 5n);
		expect(items(ordered)).toEqual(["group 0"]);
		put(producer, 1n, false);
		expect(items(ordered)).toEqual(["group 1", "group 2"]);
		put(producer, 3n, false);
		expect(items(ordered)).toEqual(["group 3", "gap 4..5 (not found)"]);
	}));

test("the last gap goes out before the end, and the read then ends", async () => {
	using clock = manual();
	const local = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const read = local.subscribe(withMax({ delay: { max: null } })).ordered();
	put(local, 0n);
	drop(local, 1n, 2n);
	put(local, 2n);
	local.finish();
	expect(items(read)).toEqual(["group 0", "gap 1..2 (not found)", "group 2"]);
	const end = read.nextItem();
	expect(await settlesWithin(end, clock)).toBe(true);
	expect(await end).toBeUndefined();
});

test("a copy's drop past the end names nothing, as a relay past its SUBSCRIBE_END agrees", async () => {
	using clock = manual();
	const copy = receivedTrack();
	const read = copy.subscribe(withMax({ delay: { max: null } })).ordered();
	put(copy, 0n, false);
	drop(copy, 1n, 2n);
	copy.finish();
	expect(items(read)).toEqual(["group 0"]);
	const end = read.nextItem();
	expect(await settlesWithin(end, clock)).toBe(true);
	expect(await end).toBeUndefined();
});

test("finish ends past the publisher's own drops, skipping the keys up to them", async () => {
	using clock = manual();
	const cases: [string, bigint[], [bigint, bigint][], bigint, string[]][] = [
		["no drops", [0n, 1n], [], 2n, ["group 0", "group 1"]],
		["drops past the newest", [0n, 1n], [[2n, 4n]], 4n, ["group 0", "group 1", "gap 2..4 (not found)"]],
		["a hole below the drop", [0n, 1n], [[3n, 4n]], 4n, ["group 0", "group 1", "gap 3..4 (not found)"]],
		["drops only", [], [[1n, 3n]], 3n, ["gap 1..3 (not found)"]],
		["a drop of key 0", [], [[0n, 1n]], 1n, ["gap 0..1 (not found)"]],
		["a drop below the newest", [0n, 2n], [[1n, 2n]], 3n, ["group 0", "gap 1..2 (not found)", "group 2"]],
	];
	for (const [name, groups, drops, end, read] of cases) {
		const local = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
		// Held throughout: readers end without waiting for it to go.
		const requests = local.requests();
		const reader = local.subscribe(withMax({ delay: { max: null } })).ordered();
		for (const key of groups) put(local, key);
		for (const [start, stop] of drops) requests.dropGroups(start, stop);
		local.finish();
		expect(items(reader), name).toEqual(read);
		const done = reader.nextItem();
		expect(await settlesWithin(done, clock), name).toBe(true);
		expect(await done, name).toBeUndefined();
		expect((await reader.finished()).group, name).toBe(end);
	}
});

test("a publisher's own drop and end never cross, and a refused one records nothing", () => {
	const local = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const requests = local.requests();
	const read = local.subscribe(withMax({ delay: { max: null } })).ordered();
	put(local, 0n);
	requests.dropGroups(2n, 3n);
	for (const end of [1n, 2n]) {
		expect(() => local.finishAt({ group: end, frame: 0 })).toThrow(ProtocolViolation);
	}

	// An end past the drop is the publisher's: the drop is a gap before it.
	local.finishAt({ group: 4n, frame: 0 });
	for (const [start, end] of [
		[4n, 5n],
		[6n, 7n],
		[0n, 5n],
	] as const) {
		expect(() => requests.dropGroups(start, end)).toThrow();
	}
	requests.dropGroups(4n, 4n);
	requests.dropGroups(1n, 2n);
	put(local, 3n);
	expect(items(read)).toEqual(["group 0", "gap 1..3 (not found)", "group 3"]);

	// A mid-group end's final key is the next group, so its own group may be dropped either way (as
	// archive replay does for a last group that lost frame 0), the next group may not, and a closed
	// track still refuses the drop.
	const mid = { group: 2n, frame: 3 };
	const before = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	put(before, 0n);
	before.requests().dropGroups(2n, 3n);
	before.finishAt(mid);
	const after = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const afterRequests = after.requests();
	const afterRead = after.subscribe(withMax({ delay: { max: null } })).ordered();
	put(after, 0n);
	after.finishAt(mid);
	afterRequests.dropGroups(2n, 3n);
	expect(() => afterRequests.dropGroups(3n, 4n)).toThrow();
	after.close();
	expect(() => afterRequests.dropGroups(3n, 4n)).toThrow();
	// A closed track records nothing a reader still draining it would see.
	afterRequests.dropGroups(1n, 2n);
	expect(items(afterRead)).toEqual(["group 0", "gap 2..3 (not found)"]);

	// A fill's miss past the newest group answers a reader that asked past what the source had,
	// not the publisher: the end forgets it rather than refusing.
	const missed = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	missed.requests();
	const missedRead = missed.subscribe(withMax({ delay: { max: null } })).ordered();
	put(missed, 0n);
	drop(missed, 3n, 4n);
	missed.finish();
	expect(items(missedRead)).toEqual(["group 0"]);
});

test("no group follows its gap, whether the gap went out alone or below a held group", () => {
	const alone = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const first = alone.subscribe(withMax({ delay: { max: null } })).ordered();
	put(alone, 0n);
	drop(alone, 1n, 2n);
	expect(items(first)).toEqual(["group 0", "gap 1..2 (not found)"]);
	put(alone, 1n);
	put(alone, 2n);
	expect(items(first)).toEqual(["group 2"]);

	const held = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const second = held.subscribe(withMax({ delay: { max: null } })).ordered();
	put(held, 0n);
	drop(held, 1n, 2n);
	put(held, 3n);
	expect(second.tryNextItem()?.kind).toBe("group");
	const gap = second.tryNextItem();
	expect(gap?.kind === "gap" && [gap.start, gap.end]).toEqual([1n, 2n]);
	put(held, 1n);
	expect(items(second)).toEqual(["group 3"]);
});

test("a gap is returned once, even when a later drop names it again", () =>
	withClock((clock) => {
		const producer = unanchoredTrack();
		const ordered = producer.subscribe(withMax({ delay: { max: Duration.millis(50) } })).ordered();
		put(producer, 0n, false);
		put(producer, 2n, false);
		expect(items(ordered)).toEqual(["group 0"]);
		// The budget gives up on the group still owed, as stale.
		clock.jump(Duration.millis(50));
		expect(items(ordered)).toEqual(["gap 1..2 (old)", "group 2"]);
		drop(producer, 1n, 2n);
		put(producer, 3n, false);
		expect(items(ordered)).toEqual(["group 3"]);
	}));

test("a skip leaves a gap still waiting, and the drop stays one", () =>
	withClock(() => {
		const producer = receivedTrack();
		const ordered = producer.subscribe(withMax({ delay: { max: null } })).ordered();
		put(producer, 0n, false);
		put(producer, 2n, false);
		drop(producer, 4n, 8n);
		expect(items(ordered)).toEqual(["group 0"]);
		hooks.skipTrackGroups(producer, 5n, 7n);
		drop(producer, 1n, 2n);
		expect(items(ordered)).toEqual(["gap 1..2 (not found)", "group 2"]);
		put(producer, 3n, false);
		expect(items(ordered)).toEqual(["group 3", "gap 4..8 (not found)"]);
	}));

test("a cached group the seek passes as stale is a gap", () =>
	withClock((clock) => {
		const producer = unanchoredTrack();
		put(producer, 0n, false);
		put(producer, 1n, false);
		clock.jump(Duration.millis(100));
		put(producer, 2n, false);
		const ordered = producer.subscribe(withMax({ delay: { max: Duration.millis(50) } })).ordered();
		expect(items(ordered)).toEqual(["gap 0..1 (old)", "group 1", "group 2"]);
	}));

// A gap says when the latest group it gives up landed: one the read passed as stale, and none for
// keys that never came. Mirrors the Rust `a_gap_reports_when_what_it_gives_up_landed`.
test("a gap reports when what it gives up landed", () =>
	withClock((clock) => {
		const landed = (ordered: Ordered): string[] => {
			const out: string[] = [];
			for (let item = ordered.tryNextItem(); item; item = ordered.tryNextItem()) {
				if (item.kind === "group") {
					out.push(`group ${item.group.start}`);
					item.group.close();
				} else {
					out.push(`gap ${item.start}..${item.end} ${item.landed?.since(first).asMillis() ?? "never"}`);
				}
			}
			return out;
		};
		const producer = unanchoredTrack();
		const first = now();
		clock.jump(Duration.millis(5));
		put(producer, 0n, false);
		put(producer, 1n, false);
		clock.jump(Duration.millis(100));
		put(producer, 2n, false);
		const ordered = producer.subscribe(withMax({ delay: { max: Duration.millis(50) } })).ordered();
		drop(producer, 3n, 4n);
		put(producer, 4n, false);
		// Group 0 landed 5 ms in, before it went stale, and group 3 never did.
		expect(landed(ordered)).toEqual(["gap 0..1 5", "group 1", "group 2", "gap 3..4 never", "group 4"]);
	}));

// Rust reports it Old; JS keeps no record below the read, so its memory stays bounded.
test("a local track's late arrival is no gap", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const ordered = producer.subscribe(withMax({ delay: { max: null } })).ordered();
	put(producer, 0n);
	put(producer, 5n);
	expect(items(ordered)).toEqual(["group 0", "group 5"]);
	put(producer, 3n);
	expect(items(ordered)).toEqual([]);
	put(producer, 6n);
	expect(items(ordered)).toEqual(["group 6"]);
});

test("a gap is clipped to the reader's range", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const ordered = producer
		.subscribe(withMax({ delay: { max: null } }))
		.ordered()
		.withRange({ start: { included: 2n }, end: { excluded: 4n } });
	drop(producer, 0n, 6n);
	put(producer, 5n);
	expect(items(ordered)).toEqual(["gap 2..4 (not found)"]);
});

test("the frame helpers read past a gap", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const ordered = producer.subscribe(withMax({ delay: { max: null } })).ordered();
	put(producer, 0n);
	drop(producer, 1n, 2n);
	put(producer, 2n);
	expect((await ordered.readFrame())?.group).toBe(0n);
	expect((await ordered.readFrame())?.group).toBe(2n);
});

test("a local track waits for what it asked a fill for, and reports a gap once the budget gives up", () =>
	withClock((clock) => {
		const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
		const requests = producer.requests();
		const ordered = producer.subscribe(withMax({ delay: { max: Duration.millis(50) } })).ordered();
		put(producer, 0n);
		put(producer, 2n);
		expect(items(ordered)).toEqual(["group 0"]);
		// Group 1 lands late, within the budget, as a group does.
		put(producer, 1n);
		expect(items(ordered)).toEqual(["group 1", "group 2"]);
		put(producer, 4n);
		expect(items(ordered)).toEqual([]);
		clock.jump(Duration.millis(50));
		expect(items(ordered)).toEqual(["gap 3..4 (old)", "group 4"]);
		requests.close();
	}));

test("a gap moves the read past it, so a group landing there after is no group", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const ordered = producer.subscribe(withMax({ delay: { max: null } })).ordered();
	put(producer, 0n);
	expect(items(ordered)).toEqual(["group 0"]);
	drop(producer, 1n, 2n);
	expect(items(ordered)).toEqual(["gap 1..2 (not found)"]);
	put(producer, 1n);
	expect(items(ordered)).toEqual([]);
	put(producer, 2n);
	expect(items(ordered)).toEqual(["group 2"]);
});

test("a group held past a gap, under a cap lowered off it, still sees the read end", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const ordered = producer.subscribe(withMax({ delay: { max: null } })).ordered();
	put(producer, 0n);
	drop(producer, 1n, 2n);
	put(producer, 2n);
	expect((await ordered.nextItem())?.group?.start).toBe(0n);
	expect((await ordered.nextItem())?.kind).toBe("gap");
	ordered.withRange({ end: { excluded: 2n } });
	expect(ordered.tryNextItem()).toBeUndefined();
	const pending = ordered.nextItem();
	ordered.close();
	const ended = await Promise.race([
		pending.then(
			(item) => (item === undefined ? "ended" : `item ${item.kind}`),
			(err: Error) => `rejected ${err.message}`,
		),
		sleep(Duration.millis(100)).then(() => "hung"),
	]);
	expect(ended).toBe("ended");
});

test("an overtaken group passes the owed holes below it as gaps", () =>
	withClock((clock) => {
		const producer = unanchoredTrack();
		const ordered = producer.subscribe(withMax({ delay: { max: Duration.millis(50) } })).ordered();
		put(producer, 0n, false);
		expect(items(ordered)).toEqual(["group 0"]);
		// Group 1 is owed; group 3 lands, then group 2 after it, which falls past the budget while
		// the wall clock still spares the hole at 1: only that hole would make the read wait.
		put(producer, 3n, false);
		clock.jump(Duration.millis(30));
		put(producer, 2n, false);
		clock.jump(Duration.millis(30));
		expect(items(ordered)).toEqual(["gap 1..2 (old)", "group 2", "group 3"]);
	}));

test("an ordered read's record holds only what lies ahead of it", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const sub = producer.subscribe(withMax({ delay: { max: null } }));
	const ordered = sub.ordered();
	// Keyed apart, as audio by timestamp is: each group would be a run of its own.
	for (let i = 0n; i < 3000n; i++) {
		put(producer, i * 20n);
		expect(items(ordered)).toEqual([`group ${i * 20n}`]);
		expect(hooks.reportedRuns(sub)).toBeLessThanOrEqual(1);
	}
	// Unlike Rust, a group a local track produces below the read is told as nothing.
	put(producer, 10n);
	put(producer, 2998n * 20n + 10n);
	expect(items(ordered)).toEqual([]);
});

// A key-order read, as a route copy is read, folds at each hand-out while the keys it passed
// still wait to be reported.
test("a session-fed key-order read folds without losing the keys it passed", () =>
	withClock((clock) => {
		const producer = unanchoredTrack();
		const sub = hooks.serves(producer.subscribe(withMax({ delay: { max: Duration.millis(50) } })));
		const read = () => {
			const out: string[] = [];
			for (let drop = hooks.tryDrop(sub); drop; drop = hooks.tryDrop(sub))
				out.push(`drop ${drop.start}..${drop.end}`);
			const next = hooks.tryNextGroup(sub);
			if (next.kind === "group") {
				next.group.close();
				out.push(`group ${next.group.start}`);
			}
			for (let drop = hooks.tryDrop(sub); drop; drop = hooks.tryDrop(sub))
				out.push(`drop ${drop.start}..${drop.end}`);
			return out;
		};
		put(producer, 0n, false);
		expect(read()).toEqual(["group 0"]);
		for (let i = 1n; i <= 100n; i++) {
			// Group 3i-2 never lands, and 3i-1 turns stale behind 3i: the read passes both to hand
			// out 3i, and still reports them.
			put(producer, 3n * i, false);
			clock.jump(Duration.millis(30));
			put(producer, 3n * i - 1n, false);
			clock.jump(Duration.millis(30));
			expect(read()).toEqual([`group ${3n * i}`, `drop ${3n * i - 2n}..${3n * i}`]);
		}
		expect(hooks.reportedRuns(sub)).toBeLessThanOrEqual(2);
		sub.close();
	}));

test("a gap the bounds left out below the read never pins its record", () => {
	const producer = receivedTrack();
	const sub = producer.subscribe(withMax({ delay: { max: null } }));
	const ordered = sub.ordered();
	put(producer, 0n, false);
	expect(items(ordered)).toEqual(["group 0"]);
	// Group 1 is owed, so the gap at 2 waits; the bounds then leave both out.
	drop(producer, 2n, 3n);
	expect(items(ordered)).toEqual([]);
	ordered.withRange({ start: { included: 3n } });
	for (let i = 0n; i < 1000n; i++) {
		const key = 3n + i * 20n;
		put(producer, key, false);
		hooks.skipTrackGroups(producer, key + 1n, key + 20n);
		expect(items(ordered)).toEqual([`group ${key}`]);
	}
	expect(hooks.reportedRuns(sub)).toBeLessThanOrEqual(1);
	// The read never goes back, so widening the bounds again offers nothing below it.
	ordered.withRange({ start: { included: 0n } });
	expect(items(ordered)).toEqual([]);
});

test("a key-order read draining its drops folds its record", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const sub = producer.subscribe(withMax({ delay: { max: null } }));
	// Keyed apart with the keys between skipped, so each skip is a run of its own.
	for (let i = 0n; i < 3000n; i++) {
		put(producer, i * 20n);
		hooks.skipTrackGroups(producer, i * 20n + 1n, i * 20n + 20n);
		const read = hooks.tryNextGroup(sub);
		if (read.kind === "group") read.group.close();
		while (hooks.tryDrop(sub));
	}
	expect(hooks.reportedRuns(sub)).toBeLessThanOrEqual(1);
	sub.close();
});

test("a read returning only gaps keeps its handed-out record compact", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const sub = producer.subscribe(withMax({ delay: { max: null } }));
	const ordered = sub.ordered();
	put(producer, 0n);
	expect(items(ordered)).toEqual(["group 0"]);
	for (let i = 1n; i <= 100n; i++) {
		hooks.skipTrackGroups(producer, i * 20n - 19n, i * 20n);
		drop(producer, i * 20n, i * 20n + 1n);
		expect(items(ordered)).toEqual([`gap ${i * 20n}..${i * 20n + 1n} (not found)`]);
	}
	expect(hooks.deliveredRuns(sub)).toBe(1);
});

test("an ordered read hands out nothing past a time start still waiting to be placed", () => {
	const producer = receivedTrack();
	put(producer, 2000n, false);
	const ordered = producer.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 1500n }] })).ordered();
	expect(items(ordered)).toEqual([]);
	// A session's tail holds the read at the answered start's group until it lands, and says
	// nothing lies between it and 2000.
	hooks.timeStarts(producer, [[1500n, 1000n]]);
	put(producer, 1000n, false);
	hooks.skipTrackGroups(producer, 1001n, 2000n);
	expect(items(ordered)).toEqual(["group 1000", "group 2000"]);
});

// A time start is history, which no budget moves: an answer past its time places it, whatever max
// the reader asks elsewhere. Mirrors the Rust `an_answered_time_start_places_whatever_the_budget`.
test("an answered time start places whatever the budget", () => {
	const producer = receivedTrack();
	put(producer, 2000n, false);
	const subscriber = producer.subscribe({ ranges: [{ start: 1500n }] });
	// The publisher started the range asked from 1500 past it, so the range starts there.
	hooks.timeStarts(producer, [[1500n, 2000n]]);
	expect(hooks.servingResolved(subscriber)).toEqual([{ start: 2000n, end: undefined, floored: true }]);
	subscriber.close();
});

// Mirrors the Rust `a_stale_drop_places_no_time_start_past_a_held_group`.
test("a stale drop places no time start past a held group", () => {
	const producer = anchoredTrack();
	put(producer, 1000n);
	put(producer, 2000n);
	hooks.skipTrackGroups(producer, 1001n, 1400n);
	hooks.dropTrackGroups(producer, 1400n, 1401n, staleHole(100));
	hooks.skipTrackGroups(producer, 1401n, 2000n);
	const from = { ranges: [{ start: 1500n }] };
	const waiting = producer.subscribe(from);
	// A time start never goes stale, so it may still get 1400.
	expect(hooks.servingResolved(waiting)).toEqual([undefined]);
	waiting.close();
	hooks.skipTrackGroups(producer, 1400n, 1401n);
	const placed = producer.subscribe(from);
	expect(hooks.servingResolved(placed)[0]?.start).toBe(1000n);
	placed.close();
});

test("a time start no answer for its own time places asks upstream for it", () => {
	const producer = receivedTrack();
	put(producer, 2000n, false);
	const subscriber = producer.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 1500n }] }));
	expect(hooks.requested(producer).asks()).toEqual([1500n]);
	// Answers for other times place nothing at it: the oldest group's range starting at 2000 may
	// have expired the group containing it, and a range from 1000 says nothing past its own time.
	hooks.timeStarts(producer, [
		[0n, 2000n],
		[1000n, 1000n],
	]);
	expect(hooks.servingResolved(subscriber)).toEqual([undefined]);
	// Its own range started past it, there.
	hooks.timeStarts(producer, [[1500n, 2000n]]);
	expect(hooks.servingResolved(subscriber)).toEqual([{ start: 2000n, end: undefined, floored: true }]);
	expect(hooks.requested(producer).asks()).toEqual([]);
	subscriber.close();
});

// Mirrors the Rust `a_held_group_waits_for_a_time_start_that_may_place_at_it`.
for (const placed of [2n, 4n]) {
	test(`a group held behind a gap waits for an update's time start that may place at it (placed at ${placed})`, async () => {
		const producer = receivedTrack();
		const ordered = producer.subscribe(withMax({ delay: { max: null } })).ordered();
		put(producer, 0n, false);
		drop(producer, 1n, 2n);
		put(producer, 2n, false);
		expect(ordered.tryNextItem()?.group?.start).toBe(0n);
		expect(ordered.tryNextItem()).toMatchObject({ kind: "gap", start: 1n, end: 2n });
		if (placed === 4n) drop(producer, 3n, 4n);
		// Group 2 may contain time 5 until the start places.
		ordered.update(withMax({ delay: { max: null }, ranges: [{ start: 5n }] }));
		expect(items(ordered)).toEqual([]);
		const next = ordered.nextItem();
		hooks.timeStarts(producer, [[5n, placed]]);
		if (placed === 2n) {
			expect((await next)?.group?.start).toBe(2n);
			return;
		}
		hooks.skipTrackGroups(producer, 3n, 4n);
		put(producer, 4n, false);
		expect((await next)?.group?.start).toBe(4n);
	});
}

test("a held group waiting on a time start keeps a read at its cap waiting for the start", async () => {
	const producer = receivedTrack();
	const ordered = producer
		.subscribe(withMax({ delay: { max: null } }))
		.withRange({ end: { excluded: 3n } })
		.ordered();
	put(producer, 0n, false);
	drop(producer, 1n, 2n);
	put(producer, 2n, false);
	expect(ordered.tryNextItem()?.group?.start).toBe(0n);
	expect(ordered.tryNextItem()).toMatchObject({ kind: "gap", start: 1n, end: 2n });
	ordered.update(withMax({ delay: { max: null }, ranges: [{ start: 5n }] }));
	const next = ordered.nextItem();
	// The track ends past the cap, but upstream still places the start.
	producer.finishAt({ group: 10n, frame: 0 });
	hooks.timeStarts(producer, [[5n, 2n]]);
	expect((await next)?.group?.start).toBe(2n);
});

// Mirrors the Rust `a_closed_track_releases_groups_past_a_held_group_its_join_never_placed`.
test("a closed track releases the groups past a held group its live join never placed", () => {
	const producer = receivedTrack();
	const ordered = producer.subscribe(withMax({ delay: { max: null } })).ordered();
	putFetched(producer, 0n);
	drop(producer, 1n, 2n);
	putFetched(producer, 2n);
	hooks.skipTrackGroups(producer, 3n, 4n);
	putFetched(producer, 4n);
	expect(ordered.tryNextItem()?.group?.start).toBe(0n);
	expect(ordered.tryNextItem()).toMatchObject({ kind: "gap", start: 1n, end: 2n });
	// Its upstream has yet to say which group is the latest, so the join may start at group 2.
	hooks.awaitEdge(producer);
	ordered.update({ ranges: [LATEST, { start: 4n }] });
	expect(items(ordered)).toEqual([]);
	producer.finishAt({ group: 5n, frame: 0 });
	producer.close();
	expect(items(ordered)).toEqual(["group 4"]);
});

// As the Rust `a_closed_track_keeps_a_held_group_its_fills_never_placed`, with a join ending below the
// latest group in place of one never placed: a fetched group marks the live edge here.
test("a closed track keeps a held group no range takes", () => {
	const producer = receivedTrack();
	const sub = producer.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 0n }] }));
	const ordered = sub.ordered();
	for (const key of [0n, 2n, 4n]) putFetched(producer, key);
	drop(producer, 1n, 2n);
	expect(ordered.tryNextItem()?.group?.start).toBe(0n);
	expect(ordered.tryNextItem()).toMatchObject({ kind: "gap", start: 1n, end: 2n });
	ordered.update({ ranges: [{ ...LATEST, end: 1n }] });
	producer.finishAt({ group: 5n, frame: 0 });
	producer.close();
	// Both groups stay buffered: the read ends as the track did.
	expect(items(ordered)).toEqual([]);
	expect(hooks.keyAfter(sub, 2n)).toBe(4n);
	ordered.update(withMax({ delay: { max: null }, ranges: [{ start: 0n }] }));
	expect(items(ordered)).toEqual(["group 2", "gap 3..4 (not found)", "group 4"]);
});

test("a track closed with an error keeps a held group for a widening", () => {
	const producer = receivedTrack();
	const sub = producer.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 0n }] }));
	const ordered = sub.ordered();
	for (const key of [0n, 2n, 4n]) putFetched(producer, key);
	drop(producer, 1n, 2n);
	expect(ordered.tryNextItem()?.group?.start).toBe(0n);
	expect(ordered.tryNextItem()).toMatchObject({ kind: "gap", start: 1n, end: 2n });
	ordered.update({ ranges: [{ ...LATEST, end: 1n }] });
	const error = new StreamError(StreamCode.NotFound);
	hooks.abortTrack(producer, error);
	expect(() => ordered.tryNextItem()).toThrow(error);
	// The read ended as the track did, and group 2 is still held for the ranges to widen back over.
	ordered.update(withMax({ delay: { max: null }, ranges: [{ start: 0n }] }));
	expect(ordered.tryNextItem()?.group?.start).toBe(2n);
});

// Mirrors the Rust `a_successors_first_frame_wakes_an_ordered_read_owed_a_gap`.
test("a successor's first frame wakes an ordered read owed a gap", async () => {
	using clock = manual();
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	hooks.receiveTrack(producer);
	const ordered = producer.subscribe(withMax({ delay: { max: Duration.millis(500) } })).ordered();
	put(producer, 0n);
	expect(items(ordered)).toEqual(["group 0"]);
	const two = hooks.createEmpty(producer, 2n);
	const three = hooks.createEmpty(producer, 3n);
	const next = ordered.nextItem();
	expect(await settlesWithin(next, clock)).toBe(false);
	// The edge moves to 2000, but group 1 reaches as far as group 3 starts: still in budget.
	three.writeFrame(textFrame("x", Timestamp.fromMillis(2000)));
	expect(await settlesWithin(next, clock)).toBe(false);
	// Group 2 starting at 100 ends group 1 there, 1900ms behind the edge.
	two.writeFrame(textFrame("x", Timestamp.fromMillis(100)));
	expect(await settlesWithin(next, clock)).toBe(true);
	expect(await next).toMatchObject({ kind: "gap", start: 1n, end: 2n });
	expect(items(ordered)).toEqual(["group 2", "group 3"]);
});

test("a held group drains before the track's abort", async () => {
	const producer = anchoredTrack();
	const ordered = producer.subscribe(withMax({ delay: { max: null } })).ordered();
	put(producer, 0n);
	drop(producer, 1n, 2n);
	put(producer, 2n);
	expect(ordered.tryNextItem()?.group?.start).toBe(0n);
	expect(ordered.tryNextItem()).toMatchObject({ kind: "gap", start: 1n, end: 2n });
	const error = new StreamError(StreamCode.NotFound);
	hooks.abortTrack(producer, error);
	expect((await ordered.nextItem())?.group?.start).toBe(2n);
	await expect(ordered.nextItem()).rejects.toBe(error);
});

// Mirrors the Rust `a_held_groups_successor_rules_out_a_time_start_past_it`.
test("a held group's successor rules out a time start past it", () => {
	const producer = anchoredTrack();
	const ordered = producer.subscribe(withMax({ delay: { max: null } })).ordered();
	put(producer, 0n);
	drop(producer, 1n, 2n);
	put(producer, 2n);
	hooks.skipTrackGroups(producer, 3n, 4n);
	put(producer, 4n);
	expect(ordered.tryNextItem()?.group?.start).toBe(0n);
	expect(ordered.tryNextItem()).toMatchObject({ kind: "gap", start: 1n, end: 2n });
	// Group 4 starts at time 4, so time 5 lies in it or later, never in group 2.
	ordered.update(withMax({ delay: { max: null }, ranges: [{ start: 4n }, { start: 5n }] }));
	expect(items(ordered)).toEqual(["group 4"]);
});

test("a held group's successor bounds it by key, not by its first frame's time", () => {
	const producer = anchoredTrack();
	const ordered = producer.subscribe(withMax({ delay: { max: null } })).ordered();
	put(producer, 0n);
	drop(producer, 1n, 2n);
	put(producer, 2n);
	const ten = hooks.createEmpty(producer, 10n);
	ten.writeFrame(textFrame("x", Timestamp.fromMillis(4)));
	ten.finish();
	expect(ordered.tryNextItem()?.group?.start).toBe(0n);
	expect(ordered.tryNextItem()).toMatchObject({ kind: "gap", start: 1n, end: 2n });
	// Group 10 presents from time 4, but time starts resolve by key, so time 5 may lie in group 2.
	ordered.update(withMax({ delay: { max: null }, ranges: [{ start: 5n }] }));
	expect(items(ordered)).toEqual([]);
	hooks.timeStarts(producer, [[5n, 2n]]);
	expect(items(ordered)).toEqual(["group 2"]);
});

// Mirrors the Rust `a_held_group_a_waiting_time_start_lies_past_is_passed`.
test("a group held behind a gap is passed once an update's waiting time start lies past its end", () => {
	const producer = receivedTrack();
	const ordered = producer.subscribe(withMax({ delay: { max: null } })).ordered();
	put(producer, 0n, false);
	drop(producer, 1n, 2n);
	const group = hooks.createEmpty(producer, 2n);
	group.writeFrame(textFrame("x", Timestamp.unscaled(2n)));
	group.finishAt(3n);
	expect(ordered.tryNextItem()?.group?.start).toBe(0n);
	expect(ordered.tryNextItem()).toMatchObject({ kind: "gap", start: 1n, end: 2n });
	// Group 2 ends at time 3, so time 5 lies in a later group.
	ordered.update(withMax({ delay: { max: null }, ranges: [{ start: 5n }] }));
	expect(items(ordered)).toEqual([]);
	hooks.skipTrackGroups(producer, 3n, 10n);
	put(producer, 10n, false);
	expect(items(ordered)).toEqual(["group 10"]);
});

test("a group held behind a gap is passed once upstream answers an update's time start past it", () => {
	const producer = receivedTrack();
	const ordered = producer.subscribe(withMax({ delay: { max: null } })).ordered();
	put(producer, 0n, false);
	drop(producer, 1n, 2n);
	put(producer, 2n, false);
	expect(ordered.tryNextItem()?.group?.start).toBe(0n);
	expect(ordered.tryNextItem()).toMatchObject({ kind: "gap", start: 1n, end: 2n });
	ordered.update(withMax({ delay: { max: null }, ranges: [{ start: 5n }] }));
	// The publisher started the range at 10, so group 2 holds no time it asks for.
	hooks.timeStarts(producer, [[5n, 10n]]);
	expect(items(ordered)).toEqual([]);
	hooks.skipTrackGroups(producer, 3n, 10n);
	put(producer, 10n, false);
	expect(items(ordered)).toEqual(["group 10"]);
});

test("a waiting time start holds back a gap above its group", () => {
	const producer = receivedTrack();
	put(producer, 2000n, false);
	drop(producer, 1500n, 1600n);
	const ordered = producer.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 1500n }] })).ordered();
	expect(items(ordered)).toEqual([]);
	hooks.timeStarts(producer, [[1500n, 1000n]]);
	put(producer, 1000n, false);
	hooks.skipTrackGroups(producer, 1001n, 1500n);
	hooks.skipTrackGroups(producer, 1600n, 2000n);
	expect(items(ordered)).toEqual(["group 1000", "gap 1500..1600 (not found)", "group 2000"]);
});

// Mirrors the Rust `an_answered_group_that_ended_short_places_no_time`.
test("a group answered for a time no longer places it once it ended short of it", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	hooks.receiveTrack(producer);
	const open = hooks.createEmpty(producer, 1000n);
	open.writeFrame({ payload: new Uint8Array(1), timestamp: Timestamp.fromMillis(1000) });
	hooks.timeStarts(producer, [[1500n, 1000n]]);
	const from = () => producer.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 1500n }] })).ordered();
	expect(from().tryNextItem()?.group?.start).toBe(1000n);
	open.finishAt(1200n);
	expect(items(from())).toEqual([]);
	hooks.skipTrackGroups(producer, 1200n, 2000n);
	put(producer, 2000n);
	expect(items(from())).toEqual(["group 2000"]);
});

// Upstream answered that no group at or before the time is left, so nothing below it is owed. Mirrors
// the Rust `Cursor::unproven`.
test("a time start before every group ends without the groups below it", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	hooks.receiveTrack(producer);
	hooks.timeStarts(producer, [[1500n, undefined]]);
	const ordered = producer.subscribe({ ranges: [{ start: 1500n, end: 2000n }] }).ordered();
	hooks.skipTrackGroups(producer, 1500n, 2001n);
	let ended = false;
	void ordered.nextItem().then((item) => {
		ended = item === undefined;
	});
	for (let i = 0; i < 20; i++) await Promise.resolve();
	expect(ended).toBe(true);
	ordered.close();
});

// Mirrors the Rust `a_retracted_answer_places_no_time`.
test("an answer naming a group retracted since places no time", () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	hooks.receiveTrack(producer);
	const open = hooks.createEmpty(producer, 1000n);
	hooks.timeStarts(producer, [
		[1500n, 1000n],
		[500n, 1000n],
	]);
	const from = (start: bigint) => producer.subscribe({ ranges: [{ start, end: start + 100n }] }).ordered();
	const asks = () => hooks.requested(producer).asks();
	const readers = [from(1500n), from(500n)];
	expect(asks()).toEqual([]);

	open.skip();
	expect(hooks.retractions(producer).peek()).toBe(1);
	readers.push(from(1500n));
	expect(asks()).toEqual([1500n]);
	// A range asked before the skip may still name the group, but not one asked since.
	const asked = hooks.dropsRevision(producer);
	expect(hooks.skippedSince(producer, 1000n, asked - 1)).toBe(true);
	expect(hooks.skippedSince(producer, 1000n, asked)).toBe(false);

	// A range asked afresh may name the same start: where the group below ends.
	hooks.timeStarts(producer, [[1500n, 1000n]]);
	for (const reader of readers) reader.tryNextItem();
	expect(asks()).toEqual([]);
	for (const reader of readers) reader.close();
});

test("a waiting time start below an ordered read's own floor holds nothing", () => {
	const producer = receivedTrack();
	put(producer, 2000n, false);
	const ordered = producer
		.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 1500n }] }))
		.withRange({ start: { included: 2000n } })
		.ordered();
	expect(items(ordered)).toEqual(["group 2000"]);
});

test("a waiting time start holds no gap once nothing from the read's floor through it may land", () => {
	const producer = receivedTrack();
	put(producer, 1000n, false);
	put(producer, 2000n, false);
	const ordered = () =>
		producer
			.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 1500n }] }))
			.withRange({ start: { included: 1500n }, end: { excluded: 1600n } })
			.ordered();
	drop(producer, 1501n, 1600n);
	const waiting = ordered();
	expect(items(waiting)).toEqual([]);
	// The group containing the time, if still to come, lies below the read's floor.
	drop(producer, 1500n, 1501n);
	expect(items(waiting)[0]).toStartWith("gap 1500..");
	expect(items(ordered())[0]).toStartWith("gap 1500..");
});

test("a stale verdict narrower than an ordered read's budget leaves its time start waiting", () => {
	const producer = receivedTrack();
	put(producer, 2000n, false);
	hooks.dropTrackGroups(producer, 1000n, 1500n, staleHole(100));
	drop(producer, 1500n, 1600n);
	const ordered = producer
		.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 1500n }] }))
		.withRange({ start: { included: 1000n }, end: { excluded: 1600n } })
		.ordered();
	// The group containing 1500 may still land for this budget.
	expect(items(ordered)).toEqual([]);
	put(producer, 1200n, false);
	// A group between 1200 and 1500 may still land, so the time waits for its upstream's answer.
	expect(items(ordered)).toEqual([]);
	hooks.timeStarts(producer, [[1500n, 1200n]]);
	hooks.skipTrackGroups(producer, 1201n, 1500n);
	expect(items(ordered)).toEqual(["group 1200", "gap 1500..1600 (not found)"]);
});

test("a stale verdict a capped ordered read rejects leaves its time start waiting", () => {
	const producer = receivedTrack();
	put(producer, 2000n, false);
	hooks.dropTrackGroups(producer, 1000n, 1500n, staleHole(10_000));
	drop(producer, 1500n, 1600n);
	const ordered = producer
		.subscribe(withMax({ delay: { max: Duration.secs(1) }, ranges: [{ start: 1500n }] }))
		.withRange({ start: { included: 1000n }, end: { excluded: 1600n } })
		.ordered();
	// Within the verdict's budget, but the cap keeps the read from the groups it rests on.
	expect(items(ordered)).toEqual([]);
	hooks.timeStarts(producer, [[1500n, 1500n]]);
	expect(items(ordered)).toEqual(["gap 1500..1600 (not found)"]);
});

// A session-fed timed copy whose wire reports where its ranges start, as the Rust `received` and
// `anchored` producer.
function anchoredTrack() {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	hooks.receiveTrack(producer);
	return producer;
}

// A stale verdict within a capped live join's budget settles none of its keys either: the cap keeps
// it from the newer groups the verdict rests on. The read asks the run again, and a gap above the
// it holds until that answer comes. Mirrors the Rust
// `a_capped_read_asks_a_stale_run_again_before_passing_a_gap_above`.
test("a capped read asks a stale run again before passing a gap above", async () => {
	const producer = anchoredTrack();
	const requests = producer.requests();
	put(producer, 900n);
	put(producer, 2000n);
	hooks.skipTrackGroups(producer, 901n, 1000n);
	hooks.dropTrackGroups(producer, 1000n, 1500n, staleHole(10_000));
	hooks.dropTrackGroups(producer, 1500n, 1600n, { reason: "drop" });
	const ordered = producer
		.subscribe(withMax({ delay: { max: Duration.secs(1) } }))
		.withRange({ start: { included: 900n }, end: { excluded: 1600n } })
		.ordered();
	expect(items(ordered)).toEqual(["group 900"]);
	const fill = await requests.requestedFill();
	expect([fill?.start, fill?.end]).toEqual([1000n, 1500n]);
	fill?.accept(1200n)?.finish();
	fill?.refuseGroups(1000n, 1200n, new StreamError(StreamCode.Old));
	fill?.refuseGroups(1201n, 1500n, new StreamError(StreamCode.Old));
	expect(items(ordered)).toEqual([
		"gap 1000..1200 (old)",
		"group 1200",
		"gap 1201..1500 (old)",
		"gap 1500..1600 (not found)",
	]);
	requests.close();
});

test.each(["live", "pending tail"])(
	"%s: an open-ended read fills only the keys its feed dropped before delivering any group",
	async (feed) => {
		const producer = anchoredTrack();
		const requests = producer.requests();
		hooks.startTrack(producer, { start: 2n });
		const ordered = producer.subscribe({ ranges: [{ start: 2n }] }).ordered();
		hooks.timeStarts(producer, [[2n, 2n]]);
		if (feed === "pending tail") hooks.endTrack(producer, { group: 7n, frame: 0 });
		hooks.loseTrackGroups(producer, 4n, 5n);
		expect(items(ordered)).toEqual([]);
		// Check the fill queued by this read without waiting for another group.
		const requested = requests.requestedFill();
		requests.close();
		ordered.close();
		const fill = await requested;
		expect([fill?.start, fill?.end]).toEqual([4n, 5n]);
	},
);

// A sparse track that goes quiet after its feed drops a group above the newest held still asks a
// fill for it: another route can deliver it. Mirrors the Rust
// `a_live_read_asks_a_group_its_quiet_feed_dropped`.
test.each(["scoped", "stale"])("%s: an open-ended read asks a group its quiet feed dropped", async (drop) => {
	const producer = anchoredTrack();
	const requests = producer.requests();
	hooks.startTrack(producer, { start: 0n });
	const ordered = producer.subscribe({ ranges: [{ start: 0n }] }).ordered();
	hooks.timeStarts(producer, [[0n, 0n]]);
	put(producer, 0n);
	expect(items(ordered)).toEqual(["group 0"]);
	if (drop === "scoped") hooks.loseTrackGroups(producer, 1n, 2n);
	else hooks.dropTrackGroups(producer, 1n, 2n, staleHole(1));
	expect(items(ordered)).toEqual([]);
	const fill = await requests.requestedFill();
	expect([fill?.start, fill?.end]).toEqual([1n, 2n]);
	fill?.accept(1n)?.finish();
	expect(items(ordered)).toEqual(["group 1"]);
	ordered.close();
	requests.close();
});

// A drop speaks for the live feed alone, so it leaves a copy a fetch still brings. The feed is done with
// the group though, so a reader asks again if that copy fails rather than wait on the feed.
test.each([false, true])("a feed's drop leaves a fetched copy still arriving, fails=%p", async (fails) => {
	const producer = anchoredTrack();
	const requests = producer.requests();
	hooks.startTrack(producer, { start: 0n });
	const ordered = producer.subscribe({ ranges: [{ start: 0n }] }).ordered();
	hooks.timeStarts(producer, [[0n, 0n]]);
	put(producer, 0n);
	const fetched = hooks.receiveGroup(producer, { start: 1n, offset: 0, fill: Number.POSITIVE_INFINITY });
	hooks.dropTrackGroups(producer, 1n, 2n, { reason: "drop" });
	expect(fetched.closed.peek()).toBeUndefined();
	if (fails) {
		hooks.abortGroup(fetched, new Error("reset"));
		expect(items(ordered)).toEqual(["group 0"]);
		const asked = requests.requestedFill();
		expect(await settlesWithin(asked, manual())).toBe(true);
		(await asked)?.accept(1n)?.finish();
		expect(items(ordered)).toEqual(["group 1"]);
	} else {
		fetched.finish();
		expect(items(ordered)).toEqual(["group 0", "group 1"]);
	}
	ordered.close();
	requests.close();
});

// A subscription keeps only so many of the runs it dropped, but its arrivals still say the feed is
// past the ones it forgot: a wire fetch asks for one rather than await it forever, and awaits the
// group between them, which the feed owes. Mirrors the Rust
// `a_fetch_asks_a_group_its_feed_dropped_even_once_forgotten`.
test("a wire fetch asks a group its feed dropped even once the drop is forgotten", async () => {
	const producer = anchoredTrack();
	hooks.proveTrack(producer);
	const requests = producer.requests();
	const end = BigInt(2 * MAX_RUNS + 10);
	hooks.reportedLargest(producer, { group: end, frame: 0 }, false);
	hooks.startTrack(producer, { start: 0n, feed: [{ start: 0n, end }] });
	for (let key = 1n; key < end; key += 2n) hooks.loseTrackGroups(producer, key, key + 1n);
	const fetch = producer.subscribe({ ranges: [{ start: 1n, end: 1n }] });
	hooks.fetches(fetch, true);
	void fetch.recvGroup().catch(() => undefined);
	const asked: unknown[] = [];
	void requests.requestedFill().then((fill) => asked.push(fill?.start, fill?.end));
	for (let i = 0; i < 10; i++) await Promise.resolve();
	expect(asked).toEqual([1n, 2n]);

	const owed = producer.subscribe({ ranges: [{ start: end - 2n, end: end - 2n }] });
	hooks.fetches(owed, true);
	void owed.recvGroup().catch(() => undefined);
	expect(await askedAgain(requests)).toBe(false);
	owed.close();
	fetch.close();
	requests.close();
});

test("a new feed does not recover drops from the subscription it replaced", async () => {
	const producer = anchoredTrack();
	const requests = producer.requests();
	hooks.startTrack(producer, { start: 2n });
	hooks.loseTrackGroups(producer, 2n, 5n);
	hooks.receiveTrack(producer);
	hooks.startTrack(producer, { start: 2n });
	const ordered = producer.subscribe({ ranges: [{ start: 2n, end: 4n }] }).ordered();
	hooks.timeStarts(producer, [[2n, 2n]]);
	expect(items(ordered)).toEqual([]);
	expect(await askedAgain(requests)).toBe(false);
	ordered.close();
	requests.close();
});

// Whether a fill is asked again within a few microtasks.
async function askedAgain(requests: ReturnType<TrackProducer["requests"]>): Promise<boolean> {
	let again = false;
	void requests.requestedFill().then((fill) => {
		if (fill) again = true;
	});
	for (let i = 0; i < 10; i++) await Promise.resolve();
	return again;
}

// A fill asks under no subscriber budget, so a run it refused as stale stays given up for the read
// waiting on it once that read widens its budget, even while the gap is still queued behind an owed
// group: nothing is asked again.
test("a widened read keeps its fill's stale refusal", async () => {
	const producer = anchoredTrack();
	const requests = producer.requests();
	put(producer, 900n);
	put(producer, 2000n);
	hooks.dropTrackGroups(producer, 1000n, 1500n, staleHole(10_000));
	const subscriber = producer
		.subscribe(withMax({ delay: { max: Duration.secs(1) } }))
		.withRange({ start: { included: 900n }, end: { excluded: 1600n } });
	const ordered = subscriber.ordered();
	// 901..1000 is still owed.
	expect(items(ordered)).toEqual(["group 900"]);
	const fill = await requests.requestedFill();
	expect([fill?.start, fill?.end]).toEqual([1000n, 1500n]);
	fill?.refuseGroups(1000n, 1500n, new StreamError(StreamCode.Old));
	// The gap waits behind 901..1000.
	expect(items(ordered)).toEqual([]);

	subscriber.update(withMax({ delay: { max: null } }));
	hooks.skipTrackGroups(producer, 901n, 1000n);
	expect(items(ordered)).toEqual(["gap 1000..1500 (old)"]);
	expect(await askedAgain(requests)).toBe(false);
	requests.close();
});

// A gap an ordered read returned stands once it widens: a read in key order never goes back.
test("a widened read keeps a stale gap it returned", async () => {
	const producer = anchoredTrack();
	const requests = producer.requests();
	put(producer, 900n);
	put(producer, 2000n);
	hooks.skipTrackGroups(producer, 901n, 1000n);
	hooks.dropTrackGroups(producer, 1000n, 1500n, staleHole(10_000));
	const subscriber = producer
		.subscribe(withMax({ delay: { max: Duration.secs(1) } }))
		.withRange({ start: { included: 900n }, end: { excluded: 1600n } });
	const ordered = subscriber.ordered();
	expect(items(ordered)).toEqual(["group 900"]);
	const fill = await requests.requestedFill();
	fill?.refuseGroups(1000n, 1500n, new StreamError(StreamCode.Old));
	expect(items(ordered)).toEqual(["gap 1000..1500 (old)"]);

	subscriber.update(withMax({ delay: { max: null } }));
	expect(items(ordered)).toEqual([]);
	expect(await askedAgain(requests)).toBe(false);
	requests.close();
});

test("a skip is no group to place a waiting time start from", () => {
	const producer = receivedTrack();
	// GROUP 2000 says the group before it is 1000, which is still on its way.
	hooks.skipTrackGroups(producer, 1001n, 2000n);
	put(producer, 2000n, false);
	const ordered = producer.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 1500n }] })).ordered();
	expect(items(ordered)).toEqual([]);
	const open = hooks.createEmpty(producer, 1000n);
	open.writeFrame(textFrame("x", Timestamp.unscaled(1000n)));
	// The skip rules out intermediate starts, but the open group may still end before 1500.
	expect(items(ordered)).toEqual([]);
	open.finish();
	expect(items(ordered)).toEqual(["group 1000", "group 2000"]);
});

test("a range answered empty places its time before every group, though a time inside it waits", () => {
	const producer = receivedTrack();
	put(producer, 2000n, false);
	// The range asked from 1000 had no group at or before it.
	hooks.timeStarts(producer, [[1000n, undefined]]);
	const at = (time: bigint) => hooks.servingResolved(producer.subscribe({ ranges: [{ start: time }] }));
	expect(at(1000n)).toEqual([{ start: 0n, end: undefined, floored: false }]);
	// A time inside the range is no time it was asked from, so it waits for an answer of its own.
	expect(at(1500n)).toEqual([undefined]);
	// GROUP 2000 says nothing lies between the time and it.
	hooks.skipTrackGroups(producer, 1000n, 2000n);
	const read = (time: bigint) => items(producer.subscribe({ ranges: [{ start: time }] }).ordered());
	expect(read(1000n)).toEqual(["group 2000"]);
	expect(read(1500n)).toEqual([]);
});

// Mirrors the Rust `a_time_end_between_*` tests in `rs/moq-net/src/model/track/test/time_anchors.rs`.
const between = withMax({ ranges: [{ start: 1500n, end: 1999n }], delay: { max: Duration.millis(30_000) } });

test("a time end between two groups ends an ordered read once the publisher created one past it", async () => {
	using clock = manual();
	const producer = new TrackProducer("test", { maxAge: null });
	const ordered = producer.subscribe(between).ordered();
	const arrival = producer.subscribe(between);
	put(producer, 1000n, false);
	expect((await ordered.nextGroup())?.start).toBe(1000n);
	expect((await arrival.recvGroup())?.start).toBe(1000n);
	const end = ordered.nextGroup();
	expect(await settlesWithin(end, clock)).toBe(false);
	// Handing out 2000 would pass every start below it; an arrival read waits, since 1500 may still come.
	put(producer, 2000n, false);
	expect(await end).toBeUndefined();
	const waiting = arrival.recvGroup();
	expect(await settlesWithin(waiting, clock)).toBe(false);
	// The ended read passed every key below its end: a group created there now is late.
	put(producer, 1500n, false);
	expect(await ordered.nextGroup()).toBeUndefined();
	expect((await waiting)?.start).toBe(1500n);

	// A group created between before a read reaches the end is still read. The time start now
	// resolves to 1500, which contains it.
	const later = producer.subscribe(between).ordered();
	expect((await later.nextGroup())?.start).toBe(1500n);
	put(producer, 1600n, false);
	expect((await later.nextGroup())?.start).toBe(1600n);
	expect(await later.nextGroup()).toBeUndefined();
});

test("a time end between appended groups ends either read at once", async () => {
	const producer = new TrackProducer("test", { maxAge: null });
	for (const key of [1000n, 2000n]) {
		const group = hooks.appendEmpty(producer, Timestamp.unscaled(key));
		group.writeFrame(textFrame("x", Timestamp.unscaled(key)));
		group.finish();
	}
	const arrival = producer.subscribe(between);
	expect((await arrival.recvGroup())?.start).toBe(1000n);
	expect(await arrival.recvGroup()).toBeUndefined();
	const ordered = producer.subscribe(between).ordered();
	expect((await ordered.nextGroup())?.start).toBe(1000n);
	expect(await ordered.nextGroup()).toBeUndefined();
});

test("a time end between received groups ends an ordered read only once the skip is proven", async () => {
	using clock = manual();
	const producer = receivedTrack();
	put(producer, 1000n, false);
	put(producer, 2000n, false);
	const ordered = producer.subscribe(between).ordered();
	// The feed may still land the group containing 1500.
	const first = ordered.nextGroup();
	expect(await settlesWithin(first, clock)).toBe(false);
	hooks.skipTrackGroups(producer, 1001n, 2000n);
	expect((await first)?.start).toBe(1000n);
	expect(await ordered.nextGroup()).toBeUndefined();
});

// Mirrors the Rust `an_ordered_read_ended_past_a_stale_group_reports_it_first`.
test("an ordered read whose window ends past a group it passed as stale reports it first", () =>
	withClock((clock) => {
		const producer = new TrackProducer("test", { timescale: Timescale.MILLI });
		const first = hooks.createEmpty(producer, 0n);
		first.writeFrame(textFrame("x", Timestamp.fromMillis(0)));
		first.finishAt(10n);
		clock.jump(Duration.millis(100));
		put(producer, 100n);
		const ordered = producer
			.subscribe(withMax({ delay: { max: Duration.millis(50) }, ranges: [{ start: 0n, end: 49n }] }))
			.ordered();
		expect(items(ordered)).toEqual(["gap 0..1 (old)"]);
		expect(ordered.tryNextItem()).toBeUndefined();
		expect(ordered.tryNextGroup()).toBeUndefined();
	}));

// A time start before every group held waits on its history lookup, and the group the lookup finds
// comes before the later one held. Ports the Rust
// `waiting_time_start::a_looked_up_time_start_reads_before_a_held_later_group`.
test("a looked-up time start reads before a held later group", async () => {
	const producer = new TrackProducer("test", { maxAge: null });
	const requests = producer.requests();
	put(producer, 66n, false);
	const ordered = producer
		.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 10n, end: 20n }, { start: 66n }] }))
		.ordered();
	expect(items(ordered)).toEqual([]);
	const fill = await requests.requestedFill();
	const group = fill?.accept(10n);
	group?.writeFrame(textFrame("x", Timestamp.unscaled(10n)));
	group?.finish();
	expect(items(ordered)).toEqual(["group 10"]);
	requests.close();
});

// A stale live group waits behind a time start still looked up, which keeps its own budget: the read
// never passes the group the lookup finds.
test("a stale group waits behind a looked-up time start", async () => {
	using clock = manual();
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const requests = producer.requests();
	put(producer, 66n);
	clock.jump(Duration.secs(5));
	put(producer, 5000n);
	clock.jump(Duration.secs(2));
	const ordered = producer
		.subscribe({
			ranges: [{ start: 10n, end: 20n }, { start: { live: { min: null, max: Duration.secs(1) } } }],
		})
		.ordered();
	expect(items(ordered)).toEqual([]);
	const fill = await requests.requestedFill();
	expect(fill?.start).toBe(10n);
	const group = fill?.accept(10n);
	group?.writeFrame(textFrame("x", Timestamp.fromMillis(10)));
	group?.finish();
	// The live join starts at its cutoff, so it reaches no key below it.
	expect(items(ordered)[0]).toBe("group 10");
	requests.close();
});

// A handler answering an ordered local reader's miss of the keys below a created group ends the
// wait: a refusal is a gap for this reader alone, and a fill closed unanswered is a recorded miss. A
// handler closing before its fill leaves no one to create those keys, so the fill closing skips
// them, and a late create of one is refused. Mirrors the Rust
// `a_local_ordered_reader_ends_its_wait_however_a_handler_answers`.
test("a local ordered reader ends its wait however a handler answers", async () => {
	for (const answer of ["refuse", "close fill", "close handler"] as const) {
		const producer = new TrackProducer("test", { maxAge: null });
		const requests = producer.requests();
		put(producer, 3n, false);
		const ordered = producer
			.subscribe(withMax({ ranges: [{ start: 0n, end: 4n }], delay: { max: null }, order: "ascending" }))
			.ordered();
		expect(items(ordered), answer).toEqual([]);
		const fill = await requests.requestedFill();
		expect([fill?.start, fill?.end], answer).toEqual([0n, 3n]);
		if (answer === "refuse") fill?.refuseGroups(0n, 3n, new StreamError(StreamCode.NotFound));
		else if (answer === "close fill") fill?.close();
		else {
			requests.close();
			fill?.close();
			expect(() => hooks.createEmpty(producer, 1n), answer).toThrow(Skipped);
		}
		const want = answer === "close handler" ? ["group 3"] : ["gap 0..3 (not found)", "group 3"];
		expect(items(ordered), answer).toEqual(want);
		requests.close();
		producer.close();
	}
});

// A bounded range judges its last group against the track's max age past its end, as a fetch of it
// does: one with no end of its own whose successor puts it past the max age is old, though nothing
// in the range follows it. One within the max age is served. The reader's own budget judges past its
// range too, but not past its local cap. Mirrors the Rust `a_bounded_range_refuses_its_last_group_past_max_age`.
test("a bounded range refuses its last group past max age", () => {
	for (const [edge, want] of [
		[2500, "gap 0..1 (old)"],
		[1500, "group 0"],
	] as const) {
		const producer = new TrackProducer("test", {
			timescale: Timescale.MILLI,
			maxAge: Duration.millis(1000),
		});
		for (const millis of [0, 1000, edge]) {
			const group = hooks.appendNext(producer);
			group.writeFrame(textFrame("x", Timestamp.fromMillis(millis)));
			group.finish();
		}
		const wide = producer.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 0n, end: 0n }] })).ordered();
		expect(items(wide)).toEqual([want]);
		// A range open past a gap leaves the bounded one before it short: group 1 sits in the gap,
		// so only the whole track puts group 0 past the max age.
		const tail = producer
			.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 0n, end: 0n }, { start: 2n }] }))
			.ordered();
		expect(items(tail)).toEqual([want, "group 2"]);
		const zero = producer.subscribe(superseding(0n)).ordered();
		expect(items(zero)).toEqual(["gap 0..1 (old)"]);
		const capped = producer
			.subscribe(superseding())
			.withRange({ end: { excluded: 1n } })
			.ordered();
		expect(items(capped)).toEqual([want]);
	}
});

test("nextSkip and tryNextSkip report in-order, interrupted, late, and trailing skips", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const requests = producer.requests();
	const ordered = producer.subscribe({ ranges: [{ order: "ascending" }] }).ordered();

	const drainSkips = () => {
		const out: [bigint, bigint][] = [];
		for (;;) {
			const skip = ordered.tryNextSkip();
			if (!skip) return out;
			out.push([skip.start, skip.end]);
		}
	};

	put(producer, 0n);
	requests.skipGroups(1n, 3n);
	requests.dropGroups(3n, 5n);
	requests.skipGroups(5n, 7n);
	put(producer, 7n);

	expect(drainSkips()).toEqual([
		[1n, 3n],
		[5n, 7n],
	]);
	expect(ordered.tryNextSkip()).toBeUndefined();

	// The key-ordered stream keeps groups and drop gaps only, never skips.
	expect(items(ordered)).toEqual(["group 0", "gap 3..5 (not found)", "group 7"]);

	// Late skip replaces the already-reported drop 3..5 below cursor: never re-enters nextItem,
	// and arrives on nextSkip without repeating 1..3 or 5..7.
	const late = ordered.nextSkip();
	requests.skipGroups(3n, 5n);
	expect(await late).toEqual({ start: 3n, end: 5n });
	expect(items(ordered)).toEqual([]);

	// Adjacent skips yield only the newly skipped part.
	requests.skipGroups(8n, 10n);
	expect(drainSkips()).toEqual([[8n, 10n]]);
	requests.skipGroups(10n, 12n);
	expect(drainSkips()).toEqual([[10n, 12n]]);

	// Trailing skip before a declared end is drained; skips past the end are clipped.
	requests.skipGroups(12n, 15n);
	requests.skipGroups(20n, 25n);
	producer.finishAt({ group: 15n, frame: 0 });
	expect(drainSkips()).toEqual([[12n, 15n]]);

	requests.close();
	producer.close();
	expect(await ordered.nextSkip()).toBeUndefined();
});

test("nextSkip clips to ranges and wakes when widened", async () => {
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const requests = producer.requests();
	put(producer, 0n);
	requests.skipGroups(1n, 5n);
	put(producer, 10n);
	requests.skipGroups(11n, 15n);
	put(producer, 20n);

	const ordered = producer.subscribe({ ranges: [{ start: 10n, end: 15n, order: "ascending" }] }).ordered();
	expect(ordered.tryNextSkip()).toEqual({ start: 11n, end: 15n });
	expect(ordered.tryNextSkip()).toBeUndefined();

	const widened = ordered.nextSkip();
	ordered.update({ ranges: [{ order: "ascending" }] });
	expect(await widened).toEqual({ start: 1n, end: 5n });
	expect(ordered.tryNextSkip()).toBeUndefined();
	requests.close();
	producer.close();
});

test("nextSkip alone resolves Start::Time via fill handler and received open group", async () => {
	// Part 1: fill lookup driven solely by `nextSkip()`.
	const producer = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	const requests = producer.requests();
	put(producer, 20n);
	requests.skipGroups(11n, 15n);

	const ordered = producer.subscribe({ ranges: [{ start: 15n, order: "ascending" }] }).ordered();
	expect(ordered.tryNextSkip()).toBeUndefined();
	const firstSkip = ordered.nextSkip();
	const fill = await requests.requestedFill();
	expect(fill).toBeDefined();
	expect(fill?.start).toBe(15n);
	expect(fill?.floor).toBe(0n);
	const group = fill?.accept(10n);
	expect(group).toBeDefined();
	group?.writeFrame(textFrame("x", Timestamp.fromMillis(10)));
	fill?.close();
	group?.finish();
	expect(await firstSkip).toEqual({ start: 11n, end: 15n });
	requests.close();
	producer.close();

	// Part 2: received wire copy with an already-open group at 1000 placing Start::Time(1500).
	const received = new TrackProducer("test", { timescale: Timescale.MILLI, maxAge: null });
	hooks.receiveTrack(received);
	const recvReq = received.requests();
	const open = hooks.createEmpty(received, 1000n);
	open.writeFrame(textFrame("x", Timestamp.fromMillis(1000)));
	recvReq.skipGroups(1001n, 1501n);

	const recvOrdered = received
		.subscribe({ ranges: [{ start: 1500n, order: "ascending" }] })
		.withRange({ end: { excluded: 1500n } })
		.ordered();
	expect(recvOrdered.tryNextSkip()).toBeUndefined();
	const pending = recvOrdered.nextSkip();
	open.writeFrame(textFrame("y", Timestamp.fromMillis(1600)));
	expect(await pending).toEqual({ start: 1001n, end: 1500n });
	open.finish();
	recvReq.close();
	received.close();
});

// A verdict the upstream subscription repeats changes nothing, so it touches no signal a reader
// waits on nor scans the track's runs, until saying it again would keep its record longer. An
// unrelated group changes neither. Mirrors the Rust
// `a_repeated_verdict_wakes_no_reader`.
test.each(["loseTrackGroups", "dropTrackGroups", "skipTrackGroups"] as const)(
	"a repeated %s wakes no reader",
	async (verdict) => {
		const producer = anchoredTrack();
		hooks.startTrack(producer, { start: 0n });
		const readers = Array.from({ length: 4 }, () => producer.subscribe({ ranges: [{ start: 0n }] }).ordered());
		hooks.timeStarts(producer, [[0n, 0n]]);
		for (const key of [0n, 2n, 4n]) put(producer, key);
		const say = (start: bigint, end: bigint) =>
			verdict === "dropTrackGroups"
				? hooks.dropTrackGroups(producer, start, end, staleHole(500))
				: hooks[verdict](producer, start, end);
		const park = async () => {
			for (const reader of readers) items(reader);
			const waiting = readers.map((reader) => reader.nextItem().catch(() => undefined));
			expect(await settlesWithin(Promise.race(waiting), manual())).toBe(false);
		};
		const spies = (["set", "update", "mutate"] as const).map((name) => spyOn(Signal.prototype, name));
		const scans = spyOn(DropSet.prototype, "overlapping");
		const changes = (start: bigint, end: bigint) => {
			for (const spy of spies) spy.mockClear();
			scans.mockClear();
			say(start, end);
			return spies.reduce((sum, spy) => sum + spy.mock.calls.length, 0);
		};
		try {
			await park();
			expect(changes(0n, 9n)).toBeGreaterThan(0);
			expect(changes(0n, 9n)).toBe(0);
			expect(changes(7n, 8n)).toBe(0);
			put(producer, 20n);
			expect(changes(0n, 9n)).toBe(0);
			expect(scans).not.toHaveBeenCalled();
			expect(changes(0n, 10n)).toBeGreaterThan(0);
			if (verdict === "dropTrackGroups") {
				manual().jump(Duration.millis(DEFAULT_EXPIRY.asMillis() / 2));
				expect(changes(0n, 10n)).toBeGreaterThan(0);
				expect(changes(0n, 10n)).toBe(0);
			}
		} finally {
			for (const spy of [...spies, scans]) spy.mockRestore();
			for (const reader of readers) reader.close();
			producer.close();
		}
	},
);
