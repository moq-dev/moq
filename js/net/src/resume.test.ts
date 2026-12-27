import { heapStats } from "bun:jsc";
import { afterEach, expect, spyOn, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import { type Dispose, race, Signal } from "@moq/signals";
import { Consumer as BroadcastConsumer, Producer as BroadcastProducer } from "./broadcast.ts";
import { DEFAULT_EXPIRY, Pool } from "./cache.ts";
import { useManualClock } from "./clock.test-util.ts";
import { defined } from "./defined.test-util.ts";
import { Dropped, NotFound, SessionCode, SessionError, StreamCode, StreamError, toStreamCode } from "./error.ts";
import type { FillGroups } from "./fill.ts";
import { type Consumer as GroupConsumer, Producer as GroupProducer } from "./group.ts";
import { WireRoute } from "./hop.ts";
import * as Identity from "./identity.ts";
import type { Session as IetfSession } from "./ietf/session.ts";
import { Subscriber as IetfSubscriber } from "./ietf/subscriber.ts";
import { Version as IetfVersion } from "./ietf/version.ts";
import { type DropRun, type Hole, hooks, staleHole } from "./internal.ts";
import type { Lister } from "./listing.ts";
import { Version } from "./lite/version.ts";
import { textFrame } from "./mock.ts";
import { Producer } from "./origin.ts";
import * as Path from "./path.ts";
import { receiveFrame, sendPayload } from "./payload.ts";
import { Front, routeFailed } from "./resume.ts";
import { Reader } from "./stream.ts";
import { everyRange, LATEST, topPolicy, withMax } from "./subscription.test-util.ts";
import { Timescale, Timestamp } from "./time.ts";
import type * as track from "./track.ts";
import { unwanted } from "./util/demand.ts";
import { GivenUp } from "./util/given_up.ts";
import { max, min } from "./util/key.ts";
import { placedAsTimes, wireHeld, wireSpan } from "./window.ts";
import { type FetchOptions, overrideBroadcastWire, wireOf } from "./wire.ts";

const INFO: track.Info = {
	compression: "none",
	timescale: null,
	maxAge: null,
	priority: 0,
	refresh: { ratio: null, interval: null },
};

/** {@link copy}'s track with a different max age, which a front refuses as a replacement. */
const INFO_REFUSED = { maxAge: Duration.secs(1) };

const IDENTITY = Identity.parse("01900000-0000-7000-8000-000000000001");
const NEWER = Identity.parse("01900000-0000-7000-8000-000000000002");
const path = Path.from("live");
const enc = new TextEncoder();
const dec = new TextDecoder();

// Each test's teardown, run after it even when it times out: a timed-out test never reaches its
// own end, and a clock left installed carries its timers into every later test.
const cleanups: (() => void)[] = [];
afterEach(() => {
	for (const cleanup of cleanups.splice(0).reverse()) cleanup();
});

/** Run `cleanup` once the test ends, after anything deferred later. */
function defer(cleanup: () => void): void {
	cleanups.push(cleanup);
}

const useClock = useManualClock();

/** A manual clock installed for the current test. */
function manual() {
	return { clock: useClock(), installed: { close() {} } };
}

async function settle() {
	await yieldNow();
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

/** A stand-in session announcing `path` under the shared identity at `cost`, serving `source`. */
function serve(origin: Producer, source: BroadcastProducer, cost: bigint) {
	const handle = wireOf(origin).receive(path, WireRoute.normalize({ identity: IDENTITY, cost }));
	void (async () => {
		for await (const request of handle.requested()) request.serve(source.consume());
	})();
	return () => handle.close();
}

/**
 * A copy of the logical track: every route's copy holds the same groups under the same sequences.
 * Resumed readers backfill superseded groups, so it sets no publisher limit.
 */
function copy(source: BroadcastProducer) {
	return copyOf(defined(source.createTrack("seq", { maxAge: null })));
}

/** {@link copy} of a track `source` already created. */
function copyOf(producer: track.Producer) {
	return {
		producer,
		write(key: bigint, frames = 1, close = true) {
			const group = hooks.createEmpty(producer, key);
			for (let frame = 0; frame < frames; frame++)
				group.writeFrame({
					payload: enc.encode(`${key}.${frame}`),
					timestamp: Timestamp.unscaled(group.start),
				});
			if (close) group.finish();
			return group;
		},
	};
}

/**
 * {@link copy} on a track timed in milliseconds, each group stamped a second per key, so a live
 * join's max judges it by presentation time, as the Rust tests' timed copies do.
 */
function timedCopy(source: BroadcastProducer) {
	return timedCopyOf(defined(source.createTrack("seq", { ...INFO, timescale: Timescale.MILLI })));
}

/** {@link timedCopy} of a track `source` already created. */
function timedCopyOf(producer: track.Producer) {
	return {
		producer,
		write(key: bigint, frames = 1, close = true) {
			const group = hooks.createEmpty(producer, key);
			for (let frame = 0; frame < frames; frame++)
				group.writeFrame({
					payload: enc.encode(`${key}.${frame}`),
					timestamp: Timestamp.fromMillis(Number(key) * 1000),
				});
			if (close) group.finish();
			return group;
		},
	};
}

/** Whether some reader asked `producer` for group `key`. Mirrors the Rust `asked_for`. */
function askedFor(producer: ReturnType<typeof copy>["producer"], key: bigint): boolean {
	return (producer.subscription.peek()?.ranges ?? []).some(
		(range) => typeof range.start === "bigint" && range.start <= key,
	);
}

/** Expect `read` to fail as past its budget, not with some other stream error. */
async function expectOld(read: Promise<unknown>) {
	const err = await read.then(
		() => undefined,
		(e: unknown) => e,
	);
	expect(err).toBeInstanceOf(StreamError);
	expect(toStreamCode(err)).toBe(StreamCode.Old);
}

/**
 * A live join of every group within `max` of the live edge: what a reader subscribing before any
 * group asks to follow the track from there.
 */
function joining(max: Duration | null): track.Subscription {
	return { ranges: [{ start: { live: { min: null, max } } }] };
}

/** Every group sequence readable without waiting. */
function drain(sub: track.Subscriber): bigint[] {
	const keys: bigint[] = [];
	for (let group = sub.tryRecvGroup(); group; group = sub.tryRecvGroup()) {
		keys.push(group.start);
		group.close();
	}
	return keys;
}

async function setup() {
	const origin = new Producer();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const disposeA = serve(origin, a, 5n);
	const request = origin.consume().request(path);
	await settle();
	const active = request.active.peek();
	if (!active) throw new Error("expected the path to resolve");
	return {
		origin,
		a,
		b,
		disposeA,
		request,
		active,
		// The cheaper route takes over once it answers.
		swap: async () => {
			const disposeB = serve(origin, b, 1n);
			await settle();
			await settle();
			return disposeB;
		},
		close: () => {
			request.close();
			disposeA();
			a.close();
			b.close();
			origin.close();
		},
	};
}

// A routed reader's join reads the live group's moq-timestamp Object ID from a route copy's cached
// group, never replaying it into a mirror, and agrees with what a mirror of it derives.
test("a routed join reads the cached timed Object ID without mirroring the group", async () => {
	const fx = await setup();
	const source = defined(fx.a.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	const reader = fx.active.track("video").subscribe({ ranges: [{}] });
	await settle();
	const group = hooks.createEmpty(source, 1000n);
	const ids: (bigint | undefined)[] = [];
	for (const [index, ms] of [1000, 1033, 1033, 1100].entries()) {
		group.writeFrame(textFrame("x", Timestamp.fromMillis(ms)));
		await settle();
		const direct = hooks.cachedTimedId(reader, 1000n, index, Timescale.MILLI);
		const mirrored = defined(hooks.cachedGroup(reader, 1000n));
		expect(direct).toBe(hooks.groupTimedId(mirrored, index, Timescale.MILLI));
		mirrored.close();
		ids.push(direct);
	}
	expect(ids).toEqual([0n, 33n, 34n, 100n]);
	group.finish();
	reader.close();
	fx.close();
});

test("returning to a route reuses its subscription and held group", async () => {
	const { clock } = manual();
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const tracks = sources.map(copy);
	const open = tracks[0].write(0n, 1, false);
	const mirrored = spyOn(open, "mirror");
	front.serve(handles[0]);
	const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
	defer(() => {
		mirrored.mockRestore();
		open.finish();
		sub.close();
		front.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	const held = sub.tryRecvGroup();
	if (!held) throw new Error("expected the held group");
	expect(dec.decode((await held.readFrame())?.payload)).toBe("0.0");
	for (let round = 0; round < 32; round++) {
		front.serve(handles[round % 2]);
		await clock.advance(Duration.ZERO);
		expect(sub.tryRecvGroup()).toBeUndefined();
		expect(mirrored.mock.calls.length).toBe(1);
	}
	tracks[1].write(1n);
	expect(drain(sub)).toEqual([1n]);
	front.serve(handles[0]);
	await clock.advance(Duration.ZERO);
	open.writeFrame({ payload: enc.encode("0.1"), timestamp: Timestamp.unscaled(open.start) });
	expect(dec.decode((await held.readFrame())?.payload)).toBe("0.1");
	tracks[0].write(2n);
	expect(drain(sub)).toEqual([2n]);
	held.close();
});

// Mirrors `a_withdrawn_copy_is_read_until_the_fallback_delivers` in rs/moq-net/src/model/origin/tests.rs.
for (const by of ["a group", "a frame", "its end", "being all that is left"] as const) {
	test(`a withdrawn copy is read until the fallback takes over by ${by}`, async () => {
		const { clock } = manual();
		const front = new Front();
		const sources = [new BroadcastProducer(), new BroadcastProducer()];
		const handles = sources.map((source) => source.consume());
		const [old, next] = sources.map(copy);
		front.serve(handles[0]);
		const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
		// Leaves early with an error, which is no failure of the copy the other still reads.
		const other = front.consumer.track("seq").subscribe({ ranges: [{}] });
		defer(() => {
			sub.close();
			front.consumer.close();
			for (const handle of handles) handle.close();
			for (const source of sources) source.close();
		});
		const read = async () => {
			await clock.advance(Duration.ZERO);
			return drain(sub);
		};
		old.write(0n);
		expect(await read()).toEqual([0n]);
		front.serve(handles[1]);
		next.write(1n);
		expect(await read()).toEqual([1n]);
		const open = old.write(1n, 1, false);

		// The front falls back to a copy that holds nothing new, as one of a silent session does.
		front.withdrew();
		front.serve(handles[0]);
		expect(await read()).toEqual([]);
		other.close(new Error("done reading"));
		expect(await read()).toEqual([]);
		next.write(2n);
		expect(await read()).toEqual([2n]);

		if (by === "its end") {
			open.finish();
			old.producer.finish();
			expect(await read()).toEqual([]);
			expect(sub.closed.peek()).toBeNull();
			return;
		}
		if (by === "being all that is left") hooks.abortTrack(next.producer, new StreamError(StreamCode.SessionClosed));
		if (by === "a frame") open.writeFrame({ payload: enc.encode("1.1"), timestamp: Timestamp.unscaled(1n) });
		expect(await read()).toEqual([]);
		// Read from the withdrawn copy still, unless the fallback took over.
		if (by === "a frame") {
			next.write(3n);
			expect(await read()).toEqual([]);
		}
		old.write(4n);
		expect(await read()).toEqual([4n]);
		old.write(5n);
		expect(await read()).toEqual([5n]);
	});
}

test("a withdrawn route failing before it delivers leaves the track to its fallback", async () => {
	const { clock } = manual();
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [old, next, later] = sources.map(copy);
	front.serve(handles[0]);
	const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
	defer(() => {
		sub.close();
		front.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	const settled = () => clock.advance(Duration.ZERO);
	old.write(0n);
	await settled();
	expect(drain(sub)).toEqual([0n]);
	// Waits on the serving copy, so it is the first to hear that copy fail.
	const finished = sub.finished();
	front.serve(handles[1]);
	await settled();
	front.withdrew();
	front.serve(handles[0]);
	await settled();
	hooks.abortTrack(next.producer, new StreamError(StreamCode.Internal));
	await settled();

	front.serve(handles[2]);
	await settled();
	later.write(1n);
	await settled();
	expect(drain(sub)).toEqual([1n]);
	later.producer.finish();
	expect((await finished).group).toBe(2n);
});

// Mirrors `a_front_refresh_moves_to_the_next_copy` in rs/moq-net/src/model/track/test/routes.rs: a pending
// refresh outlives the copy it asked, and only the logical track closing rejects it.
test("a pending refresh moves to the next copy when the one it asked closes", async () => {
	const { clock } = manual();
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const tracks = sources.map((source) => {
		const producer = defined(source.createTrack("seq", { maxAge: null, refresh: { interval: Duration.secs(5) } }));
		const group = hooks.createEmpty(producer, 0n);
		group.writeFrame({ payload: enc.encode("0"), timestamp: Timestamp.unscaled(group.start) });
		group.finish();
		return producer;
	});
	front.serve(handles[0]);
	const sub = front.consumer.track("seq").subscribe();
	defer(() => {
		sub.close();
		front.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	const refresh = sub.refresh();
	expect(await isPending(refresh)).toBe(true);
	hooks.abortTrack(tracks[0], new StreamError(StreamCode.SessionClosed));
	expect(await isPending(refresh)).toBe(true);

	front.serve(handles[1]);
	await clock.advance(Duration.ZERO);
	expect(await isPending(refresh)).toBe(true);
	await clock.advance(Duration.secs(5));
	expect(tracks[1].demand().refresh.peek()).toBe(true);
	await refresh;

	const group = hooks.createEmpty(tracks[1], 1n);
	group.writeFrame({ payload: enc.encode("1"), timestamp: Timestamp.unscaled(group.start) });
	group.finish();
	drain(sub);
	const closed = sub.refresh().catch((err: unknown) => err);
	expect(await isPending(closed)).toBe(true);
	// The serving route loses the track: the read ends it, and the refresh with it.
	hooks.abortTrack(tracks[1], new StreamError(StreamCode.Internal));
	const ended = await sub.recvGroup().catch((err: unknown) => err);
	expect(ended).toBeInstanceOf(StreamError);
	expect(await closed).toBe(ended);
	expect(await sub.refresh().catch((err: unknown) => err)).toBe(ended);
});

/**
 * A returning route resumes where a fresh copy would, and what it buffered while replaced below
 * what another route already handed out comes through the backfill: the late group once.
 */
test("a returning route backfills below the reader's newest", async () => {
	const { clock } = manual();
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [ta, tb] = sources.map(copy);
	const open = ta.write(0n, 1, false);
	const mirrored = spyOn(open, "mirror");
	front.serve(handles[0]);
	const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
	defer(() => {
		mirrored.mockRestore();
		open.finish();
		sub.close();
		front.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	const held = sub.tryRecvGroup();
	if (!held) throw new Error("expected the held group");
	front.serve(handles[1]);
	await clock.advance(Duration.ZERO);
	tb.write(10n);
	tb.write(20n);
	expect(drain(sub)).toEqual([20n, 10n]);
	ta.write(15n);
	front.serve(handles[0]);
	await clock.advance(Duration.ZERO);
	expect(mirrored.mock.calls.length).toBe(1);
	expect(drain(sub)).toEqual([15n]);
	ta.write(26n);
	expect(drain(sub)).toEqual([26n]);
	held.close();
});

test("a serving copy behind an inner front offers its group in Group Order before a replaced copy's", async () => {
	const { clock } = manual();
	const front = new Front();
	const inner = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const [ta, tb] = sources.map(copy);
	ta.write(0n);
	ta.write(2n);
	front.serve(sources[0].consume());
	const sub = front.consumer.track("seq").subscribe({ ranges: [{ start: 0n, end: 10n }] });
	defer(() => {
		sub.close();
		front.consumer.close();
		inner.consumer.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	const first = sub.tryRecvGroup();
	expect(first?.start).toBe(2n);
	first?.close();
	// The replaced copy still holds 0 unread; the serving one, behind an inner front, holds 3.
	inner.serve(sources[1].consume());
	front.serve(inner.consumer);
	tb.write(3n);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([3n, 0n]);
});

/**
 * A replaced copy holding only the header of the group at its cap, the newest it holds, offers
 * that group for the reader's budget after the serving copy passes the cap, and no longer, even
 * though the reader always finds a newer group to take. Mirrors the Rust
 * `a_held_header_ages_out_while_the_reader_takes_newer_groups`.
 */
test("a held header ages out while the reader takes newer groups", async () => {
	const { clock } = manual();
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [ta, tb] = sources.map(copy);
	front.serve(handles[0]);
	const sub = hooks.serves(front.consumer.track("seq").subscribe(withMax({ delay: { max: Duration.secs(2) } })));
	defer(() => {
		sub.close();
		front.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	ta.write(0n);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([0n]);
	// Only the header of group 1 arrives through the first route, which raises the switch's
	// boundary to it.
	ta.write(1n, 0, false);
	front.serve(handles[1]);
	await clock.advance(Duration.ZERO);
	tb.write(1n);
	// Newest first, the reader takes each newer group as it lands, and group 1 never goes first.
	for (const key of [2n, 3n, 4n]) {
		tb.write(key);
		await clock.advance(Duration.ZERO);
		const group = sub.tryRecvGroup();
		expect(group?.start).toBe(key);
		group?.close();
		await clock.advance(Duration.secs(1));
	}
	// Group 2 landed on the serving copy three seconds ago, past the budget.
	expect(drain(sub)).toEqual([]);
});

/**
 * A replaced copy holding only the header of the group at its cap offers that group no longer than
 * the reader's budget after its successor landed on the serving copy, however long the reader went
 * without looking. Mirrors the Rust `a_held_header_ages_out_while_the_reader_pauses`.
 */
test("a held header ages out while the reader pauses", async () => {
	const { clock } = manual();
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [ta, tb] = sources.map(copy);
	front.serve(handles[0]);
	const sub = hooks.serves(front.consumer.track("seq").subscribe(withMax({ delay: { max: Duration.secs(2) } })));
	defer(() => {
		sub.close();
		front.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	ta.write(0n);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([0n]);
	ta.write(1n, 0, false);
	front.serve(handles[1]);
	await clock.advance(Duration.ZERO);
	tb.write(1n);
	tb.write(2n);
	await clock.advance(Duration.secs(3));
	expect(drain(sub)).toEqual([2n]);
});

test("a held header ages out after its local successor aborts", async () => {
	const { clock } = manual();
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [ta, tb] = sources.map(copy);
	front.serve(handles[0]);
	const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: Duration.secs(2) } }));
	defer(() => {
		sub.close();
		front.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	ta.write(0n);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([0n]);
	ta.write(1n, 0, false);
	const next = ta.write(2n, 0, false);
	front.serve(handles[1]);
	await clock.advance(Duration.ZERO);
	hooks.abortGroup(next, new StreamError(StreamCode.Cancel));
	tb.write(3n);
	await clock.advance(Duration.secs(3));
	expect(drain(sub)).toEqual([3n]);
});

test("a held header ages out behind a nested front", async () => {
	const { clock } = manual();
	const front = new Front();
	const inner = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const [ta, tb] = sources.map(copy);
	front.serve(sources[0].consume());
	const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: Duration.secs(2) } }));
	defer(() => {
		sub.close();
		front.consumer.close();
		inner.consumer.close();
		for (const source of sources) source.close();
	});
	ta.write(0n);
	expect(drain(sub)).toEqual([0n]);
	ta.write(1n, 0, false);

	inner.serve(sources[1].consume());
	front.serve(inner.consumer);
	await clock.advance(Duration.ZERO);
	tb.write(2n);
	const two = defined(sub.tryRecvGroup());
	expect(two.start).toBe(2n);
	two.close();
	await clock.advance(Duration.secs(3));
	expect(sub.tryRecvGroup()).toBeUndefined();
});

/**
 * A backlog delivered at once can still age out the header by presentation time. Mirrors the Rust
 * `a_held_header_ages_out_by_presentation_time`.
 */
test("a held header ages out by presentation time", async () => {
	const { clock } = manual();
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [ta, tb] = sources.map(timedCopy);
	front.serve(handles[0]);
	const sub = hooks.serves(front.consumer.track("seq").subscribe(withMax({ delay: { max: Duration.secs(2) } })));
	defer(() => {
		sub.close();
		front.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	ta.write(0n);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([0n]);
	ta.write(1n, 0, false);
	front.serve(handles[1]);
	await clock.advance(Duration.ZERO);
	// The newest presents three seconds past where group 1 ends.
	for (const key of [1n, 2n, 3n, 4n, 5n]) tb.write(key);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).not.toContain(1n);
});

/**
 * A replaced copy's group under the reader's cap is judged only by the serving copy's groups under
 * that cap: newer groups it holds past the cap for other readers supersede nothing of this
 * reader's, even under no budget at all. Mirrors the Rust
 * `a_capped_reader_takes_a_held_group_the_serving_copy_passed_past_its_cap`.
 */
test("a capped reader takes a held group the serving copy passed past its cap", async () => {
	const { clock } = manual();
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [ta, tb] = sources.map(copy);
	front.serve(handles[0]);
	const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: Duration.ZERO } }));
	sub.withRange({ end: { excluded: 2n } });
	defer(() => {
		sub.close();
		front.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	ta.write(0n);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([0n]);
	ta.write(1n);
	for (const key of [2n, 3n, 4n]) tb.write(key);
	front.serve(handles[1]);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([1n]);
});

test("a closed copy still holding groups hands them out in the reader's new Group Order", async () => {
	const { clock } = manual();
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [ta, tb] = sources.map(copy);
	ta.write(0n);
	ta.write(1n);
	front.serve(handles[0]);
	const preferences = { delay: { max: Duration.millis(3_600_000) }, ranges: [{ start: 0n }] };
	const sub = front.consumer.track("seq").subscribe(withMax(preferences));
	defer(() => {
		sub.close();
		front.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	front.serve(handles[1]);
	await clock.advance(Duration.ZERO);
	// The replaced copy's subscription closes with groups 0 and 1 still unread.
	ta.producer.close();
	await clock.advance(Duration.ZERO);
	sub.update(withMax({ ...preferences, order: "ascending" }));
	await clock.advance(Duration.ZERO);
	tb.write(2n);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([0n, 1n, 2n]);
});

test("a group the window dropped above the serving copy's resume point is backfilled once ranges widen to it", async () => {
	const { clock } = manual();
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [ta, tb] = sources.map(copy);
	ta.write(10n);
	ta.write(50n);
	front.serve(handles[0]);
	const sub = front.consumer.track("seq").subscribe(
		everyRange(
			{
				ranges: [
					{ start: 10n, end: 10n },
					{ start: 50n, end: 50n },
				],
			},
			{ order: "ascending" },
		),
	);
	defer(() => {
		sub.close();
		front.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	const first = sub.tryRecvGroup();
	expect(first?.start).toBe(10n);
	first?.close();
	// The new copy resumes at group 10 and places time 50 at group 40, the newest it holds at
	// or before it, which the reader's window leaves out: dropped above that resume point.
	front.serve(handles[1]);
	await clock.advance(Duration.ZERO);
	tb.write(40n);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([50n]);
	sub.update({ ranges: [{ start: 40n, end: 60n }] });
	await clock.advance(Duration.ZERO);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([40n]);
});

test("a backfill places a time start its serving copy raised, at the group holding it", async () => {
	const { clock } = manual();
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [ta, tb] = sources.map(copy);
	const from = (time: bigint) => ({ ranges: [{ start: time }] });
	ta.write(6n);
	ta.write(8n);
	front.serve(handles[0]);
	const sub = front.consumer.track("seq").subscribe(from(8n));
	defer(() => {
		sub.close();
		front.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([8n]);
	// The replacement resumes from 8, holding nothing yet, so its cache places nothing.
	front.serve(handles[1]);
	await clock.advance(Duration.ZERO);
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
	sub.update(from(7n));
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([]);
	for (const key of [6n, 8n, 9n]) tb.write(key);
	await clock.advance(Duration.ZERO);
	await clock.advance(Duration.ZERO);
	expect(drain(sub).sort()).toEqual([6n, 9n]);
	expect(hooks.servingResolved(sub)[0]?.start).toBe(6n);
});

// The fold counted every key below the resume point, but no range judged the new time.
// Only the replacement can place it at the containing group. Mirrors the Rust
// `an_added_time_start_over_folded_history_below_the_resume_point_reads_it`.
test.each([false, true])(
	"a time start over folded history reads the containing group (keep live join: %p)",
	async (keep) => {
		const { clock } = manual();
		const front = new Front();
		const sources = [new BroadcastProducer(), new BroadcastProducer()];
		const handles = sources.map((source) => source.consume());
		const [ta, tb] = sources.map(copy);
		hooks.receiveTrack(tb.producer);
		front.serve(handles[0]);
		const sub = front.consumer.track("seq").subscribe(joining(Duration.ZERO));
		defer(() => {
			sub.close();
			front.consumer.close();
			for (const handle of handles) handle.close();
			for (const source of sources) source.close();
		});
		await clock.advance(Duration.ZERO);
		ta.write(10n);
		await clock.advance(Duration.ZERO);
		expect(drain(sub)).toEqual([10n]);
		ta.write(11n);
		await clock.advance(Duration.ZERO);
		expect(drain(sub)).toEqual([11n]);
		// The replacement resumes from 11, holding nothing yet, so its cache places nothing.
		front.serve(handles[1]);
		await clock.advance(Duration.ZERO);
		hooks.startTrack(tb.producer, { start: 11n, requested: 11n });
		hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
		const history = { start: 5n, end: 9n };
		const ranges = keep ? [...(joining(Duration.ZERO).ranges ?? []), history] : [history];
		sub.update({ ranges });
		await clock.advance(Duration.ZERO);
		expect(drain(sub)).toEqual([]);
		expect(hooks.servingResolved(sub).at(-1)).toBeUndefined();
		await clock.advance(Duration.ZERO);
		expect(askedFor(tb.producer, 5n)).toBe(true);
		for (const key of [4n, 7n, 11n, 13n]) tb.write(key);
		hooks.skipTrackGroups(tb.producer, 5n, 7n);
		await clock.advance(Duration.ZERO);
		await clock.advance(Duration.ZERO);
		expect(drain(sub).sort()).toEqual(keep ? [13n, 4n, 7n] : [4n, 7n]);
		expect(hooks.servingResolved(sub).at(-1)?.start).toBe(4n);
	},
);

/** Whether a reader asks `producer` for every group from `key` on. */
function askedFrom(producer: ReturnType<typeof copy>["producer"], key: bigint): boolean {
	return (producer.subscription.peek()?.ranges ?? []).some(
		(range) => typeof range.start === "bigint" && range.start <= key && range.end === undefined,
	);
}

// A history range an update adds under the serving copy's resume point, beside an unbounded one,
// keeps its backfill: the route's feed starts at the resume point, so nothing below it lands live.
// With another reader already asking the route from below, the backfill leaves the feed's
// requested start where it was, so only a fill answers it. Mirrors the Rust
// `a_history_range_added_beside_an_unbounded_one_keeps_its_backfill`.
test.each([false, true])(
	"a history range added beside an unbounded one keeps its backfill (other reader: %p)",
	async (other) => {
		const K = 1_000_000n;
		const { clock } = manual();
		const front = new Front();
		const sources = [new BroadcastProducer(), new BroadcastProducer()];
		const handles = sources.map((source) => source.consume());
		const [ta, tb] = sources.map(timedCopy);
		for (const t of [ta, tb]) hooks.receiveTrack(t.producer);
		// The route holds each fill open, unanswered, as one still looking its groups up does.
		const requests = tb.producer.requests();
		const fills: track.FillGroups[] = [];
		void (async () => {
			for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill())
				fills.push(fill);
		})();
		front.serve(handles[0]);
		const sub = front.consumer.track("seq").subscribe({ ranges: [{ start: { live: { min: null, max: null } } }] });
		const early = other ? tb.producer.subscribe({ ranges: [{ start: 0n, end: 10n }] }) : undefined;
		defer(() => {
			early?.close();
			for (const fill of fills) fill.close();
			requests.close();
			sub.close();
			front.consumer.close();
			for (const handle of handles) handle.close();
			for (const source of sources) source.close();
		});
		await clock.advance(Duration.ZERO);
		ta.write(K);
		await clock.advance(Duration.ZERO);
		expect(drain(sub)).toEqual([K]);
		front.serve(handles[1]);
		await clock.advance(Duration.ZERO);
		tb.write(K + 1n);
		await clock.advance(Duration.ZERO);
		expect(drain(sub)).toEqual([K + 1n]);
		expect(askedFrom(tb.producer, K - 1n)).toBe(false);
		hooks.startTrack(tb.producer, { start: K, requested: other ? 0n : K });
		sub.update({ ranges: [{}, { start: 0n, end: K - 1n }] });
		for (let i = 0; i < 3; i++) {
			await clock.advance(Duration.ZERO);
			expect(drain(sub)).toEqual([]);
			expect(askedFrom(tb.producer, 0n)).toBe(true);
		}
	},
);

// A backfill through an inner front whose route drops the history and ends cleanly owes nothing
// more: a read closes once the track ends, though no group came from the backfill.
test("a backfill through an inner front that ended cleanly lets the read close", async () => {
	const K = 1_000_000n;
	const { clock } = manual();
	const front = new Front();
	const inner = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [ta, tb] = sources.map(timedCopy);
	for (const t of [ta, tb]) hooks.receiveTrack(t.producer);
	front.serve(handles[0]);
	const sub = front.consumer.track("seq").subscribe({ ranges: [{ start: { live: { min: null, max: null } } }] });
	defer(() => {
		sub.close();
		front.consumer.close();
		inner.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	ta.write(K);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([K]);
	inner.serve(handles[1]);
	front.serve(inner.consumer);
	await clock.advance(Duration.ZERO);
	tb.write(K + 1n);
	await clock.advance(Duration.ZERO);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([K + 1n]);
	hooks.startTrack(tb.producer, { start: K, requested: K });
	sub.update({ ranges: [{}, { start: 0n, end: K - 1n }] });
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([]);
	// The route drops the history and ends.
	hooks.dropTrackGroups(tb.producer, 0n, K, { reason: "drop" });
	tb.producer.finish();
	tb.producer.close();
	// Nobody reads: the read closes from the copies alone.
	for (let i = 0; i < 4; i++) await clock.advance(Duration.ZERO);
	expect(sub.closed.peek()).toBeNull();
});

// As above, but the route answers one history group just before it ends: the backfill holding it
// unread through the inner front stays until the read takes it.
test("a backfill through an inner front that ended cleanly keeps its unread group", async () => {
	const K = 1_000_000n;
	const { clock } = manual();
	const front = new Front();
	const inner = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [ta, tb] = sources.map(timedCopy);
	for (const t of [ta, tb]) hooks.receiveTrack(t.producer);
	front.serve(handles[0]);
	const sub = front.consumer.track("seq").subscribe({ ranges: [{ start: { live: { min: null, max: null } } }] });
	defer(() => {
		sub.close();
		front.consumer.close();
		inner.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	ta.write(K);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([K]);
	inner.serve(handles[1]);
	front.serve(inner.consumer);
	await clock.advance(Duration.ZERO);
	tb.write(K + 1n);
	await clock.advance(Duration.ZERO);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([K + 1n]);
	hooks.startTrack(tb.producer, { start: K, requested: K });
	sub.update({ ranges: [{}, { start: 0n, end: K - 1n }] });
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([]);
	// The route answers 5, drops the rest of the history, and ends before anyone reads.
	tb.write(5n);
	hooks.dropTrackGroups(tb.producer, 0n, 5n, { reason: "drop" });
	hooks.dropTrackGroups(tb.producer, 6n, K, { reason: "drop" });
	tb.producer.finish();
	tb.producer.close();
	for (let i = 0; i < 4; i++) await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([5n]);
});

// An ordered read holding a group for an unplaced time start still runs its cursor, so the serving
// copy's fatal abort reaches it. Mirrors the Rust `a_fronts_held_group_sees_its_copys_fatal_abort`.
test("a front's held group sees its serving copy's fatal abort", async () => {
	const { clock } = manual();
	const front = new Front();
	const source = new BroadcastProducer();
	const handle = source.consume();
	const ta = copy(source);
	// Received, so only its upstream places a time start past its groups.
	hooks.receiveTrack(ta.producer);
	ta.write(0n);
	hooks.dropTrackGroups(ta.producer, 1n, 2n, { reason: "drop" });
	ta.write(2n, 1, false);
	front.serve(handle);
	const ordered = front.consumer
		.track("seq")
		.subscribe({ ranges: [{ start: 0n }] })
		.ordered();
	defer(() => {
		ordered.close();
		front.consumer.close();
		handle.close();
		source.close();
	});
	await clock.advance(Duration.ZERO);
	expect(ordered.tryNextItem()?.group?.start).toBe(0n);
	// Group 2 is held behind the gap.
	expect(ordered.tryNextItem()).toMatchObject({ kind: "gap", start: 1n, end: 2n });
	// Group 2 may still hold time 5, until a later group starts.
	ordered.update({ ranges: [{ start: 5n }] });
	await clock.advance(Duration.ZERO);
	expect(ordered.tryNextItem()).toBeUndefined();
	const error = new StreamError(StreamCode.FrameTooLarge);
	const next = ordered.nextItem();
	hooks.abortTrack(ta.producer, error);
	await expect(next).rejects.toBe(error);
});

/**
 * A front's ordered reader reports a run its copy gave up before the group above it, even when both
 * land before the next read, exactly as a reader of the copy itself does. A received stale verdict
 * that does not settle the reader is unknown to it, and with no fill to ask, the reader gives the run
 * up itself. Mirrors the Rust
 * `a_fronts_ordered_reader_reports_a_drop_landing_with_the_group_above_it` on an anchored copy.
 */
test("a front's ordered read reports a drop landing with the group above it", async () => {
	const HOUR = 3_600_000;
	const holes: Hole[] = [{ reason: "drop" }, staleHole(HOUR), staleHole(HOUR + HOUR), { reason: "old" }];
	const codes = new Map([
		[StreamCode.NotFound, "NotFound"],
		[StreamCode.Old, "Old"],
	]);
	// Every item an ordered reader hands out right now.
	const items = (ordered: track.Ordered) => {
		const read: string[] = [];
		for (let item = ordered.tryNextItem(); item; item = ordered.tryNextItem())
			read.push(
				item.kind === "gap"
					? `gap ${item.start}..${item.end} ${codes.get(toStreamCode(item.error))}`
					: `group ${item.group?.start}`,
			);
		return read;
	};
	// The copy's own lowest group, if any, and where the read starts.
	for (const [below, from] of [
		[undefined, 0n],
		[undefined, 1n],
		[0n, 1n],
	] as const) {
		for (const hole of holes) {
			for (const answered of below === undefined ? [true] : [false, true]) {
				const name = `${JSON.stringify(hole)}, ${below} from ${from}, answered ${answered}`;
				const { clock, installed } = manual();
				const front = new Front();
				const source = new BroadcastProducer();
				const handle = source.consume();
				const ta = copy(source);
				hooks.receiveTrack(ta.producer);
				if (below !== undefined) ta.write(below);
				front.serve(handle);
				const budget = withMax({ ranges: [{ start: from }], delay: { max: Duration.millis(HOUR) } });
				const routed = front.consumer.track("seq").subscribe(budget).ordered();
				const direct = ta.producer.subscribe(budget).ordered();
				try {
					await clock.advance(Duration.ZERO);
					// The upstream places time `from` at the group below it, else at `from` itself.
					if (answered) hooks.timeStarts(ta.producer, [[from, below ?? from]]);
					await clock.advance(Duration.ZERO);
					const first = answered && below !== undefined ? [`group ${below}`] : [];
					expect(items(routed), name).toEqual(first);
					expect(items(direct), name).toEqual(first);
					hooks.dropTrackGroups(ta.producer, from, 4n, hole);
					ta.write(4n);
					await clock.advance(Duration.ZERO);
					if (!answered && below !== undefined) {
						expect(items(routed), name).toEqual([]);
						expect(items(direct), name).toEqual([]);
						hooks.timeStarts(ta.producer, [[from, below]]);
						await clock.advance(Duration.ZERO);
					}
					// A superseded group is told as such; the rest, the stale run this reader gave up itself
					// with no fill to ask included, are not found.
					const code = hole.reason === "old" && hole.maxAge === undefined ? "Old" : "NotFound";
					const expected = [
						...(!answered && below !== undefined ? [`group ${below}`] : []),
						`gap ${from}..4 ${code}`,
						"group 4",
					];
					expect(items(routed), name).toEqual(expected);
					expect(items(direct), name).toEqual(expected);
				} finally {
					routed.close();
					direct.close();
					front.consumer.close();
					handle.close();
					source.close();
					installed.close();
				}
			}
		}
	}
});

/**
 * A received copy holding nothing below a time start places it only where its upstream answers: a
 * later drop and group leave the read waiting, since the upstream may place the start below them.
 * Mirrors the Rust `a_sparse_anchored_copy_waits_for_its_upstream_to_place_a_time_start`.
 */
test("a sparse received copy waits for its upstream to place a time start", async () => {
	const { clock } = manual();
	const source = new BroadcastProducer();
	const ta = copy(source);
	hooks.receiveTrack(ta.producer);
	const ordered = ta.producer
		.subscribe(withMax({ ranges: [{ start: 1n }], delay: { max: Duration.millis(3_600_000) } }))
		.ordered();
	defer(() => {
		ordered.close();
		source.close();
	});
	hooks.dropTrackGroups(ta.producer, 1n, 4n, { reason: "drop" });
	ta.write(4n);
	await clock.advance(Duration.ZERO);
	expect(ordered.tryNextItem()).toBeUndefined();
	hooks.timeStarts(ta.producer, [[1n, 1n]]);
	await clock.advance(Duration.ZERO);
	expect(ordered.tryNextItem()).toMatchObject({ kind: "gap", start: 1n, end: 4n });
	expect(ordered.tryNextItem()?.group?.start).toBe(4n);
});

/**
 * A received copy's reader that gives up the keys above a held group, with no fill to ask, still
 * waits for its upstream to place a time start that group may contain: its own verdict proves no
 * group boundary. Once the upstream places the start at the held group, the group goes out first.
 */
test("a reader's own give-up leaves a time start waiting on a held group", async () => {
	for (const routedRead of [false, true]) {
		const { clock, installed } = manual();
		const front = new Front();
		const source = new BroadcastProducer();
		const handle = source.consume();
		const ta = copy(source);
		hooks.receiveTrack(ta.producer);
		ta.write(0n);
		front.serve(handle);
		const budget = withMax({ ranges: [{ start: 1n }], delay: { max: Duration.millis(3_600_000) } });
		const ordered = routedRead
			? front.consumer.track("seq").subscribe(budget).ordered()
			: ta.producer.subscribe(budget).ordered();
		const items = () => {
			const read: string[] = [];
			for (let item = ordered.tryNextItem(); item; item = ordered.tryNextItem())
				read.push(item.kind === "gap" ? `gap ${item.start}..${item.end}` : `group ${item.group?.start}`);
			return read;
		};
		try {
			await clock.advance(Duration.ZERO);
			expect(items(), `routed ${routedRead}`).toEqual([]);
			hooks.dropTrackGroups(ta.producer, 1n, 4n, staleHole(3_600_000));
			await clock.advance(Duration.ZERO);
			expect(items(), `routed ${routedRead}`).toEqual([]);
			ta.write(4n);
			await clock.advance(Duration.ZERO);
			expect(items(), `routed ${routedRead}`).toEqual([]);
			hooks.timeStarts(ta.producer, [[1n, 0n]]);
			await clock.advance(Duration.ZERO);
			expect(items(), `routed ${routedRead}`).toEqual(["group 0", "gap 1..4", "group 4"]);
		} finally {
			ordered.close();
			front.consumer.close();
			handle.close();
			source.close();
			installed.close();
		}
	}
});

/**
 * A front's queued gap waits for an update's time start to place before it goes out: placed past the
 * gap, the ranges no longer name it. Mirrors the Rust
 * `a_fronts_queued_gap_waits_for_an_updates_time_start_to_place`.
 */
test("a front's queued gap waits for an update's time start to place", async () => {
	const { clock } = manual();
	const front = new Front();
	const source = new BroadcastProducer();
	const handle = source.consume();
	const ta = copy(source);
	hooks.receiveTrack(ta.producer);
	ta.write(0n);
	hooks.dropTrackGroups(ta.producer, 1n, 2n, { reason: "drop" });
	front.serve(handle);
	const ordered = front.consumer
		.track("seq")
		.subscribe({ ranges: [{ start: 0n }] })
		.ordered();
	defer(() => {
		ordered.close();
		front.consumer.close();
		handle.close();
		source.close();
	});
	await clock.advance(Duration.ZERO);
	expect(ordered.tryNextGroup()?.start).toBe(0n);
	ordered.update({ ranges: [{ start: 5n }] });
	await clock.advance(Duration.ZERO);
	expect(ordered.tryNextItem()).toBeUndefined();
	hooks.timeStarts(ta.producer, [[5n, 5n]]);
	ta.write(5n);
	await clock.advance(Duration.ZERO);
	expect(ordered.tryNextItem()?.group?.start).toBe(5n);
});

/**
 * A front's serving copy refusing a range's time start fails the read only until the ranges change:
 * the track does not end on it, as a direct reader's refusal does not. Mirrors the Rust
 * `Reader::poll_group`, which returns a serving copy's refusal without marking the copy done.
 */
test("a front's read recovers from its serving copy's range refusal", async () => {
	const { clock } = manual();
	const front = new Front();
	const source = new BroadcastProducer();
	const handle = source.consume();
	const ta = copy(source);
	const requests = ta.producer.requests();
	ta.write(10n);
	front.serve(handle);
	// Time 5 lies before every group held, so the copy looks it up.
	const ordered = front.consumer
		.track("seq")
		.subscribe({ ranges: [{ start: 5n, end: 6n }, { start: 10n }] })
		.ordered();
	defer(() => {
		requests.close();
		ordered.close();
		front.consumer.close();
		handle.close();
		source.close();
	});
	await clock.advance(Duration.ZERO);
	expect(ordered.tryNextItem()).toBeUndefined();
	const fill = await requests.requestedFill();
	const error = new StreamError(StreamCode.Old);
	fill?.refuseGroups(fill.start, fill.end ?? 10n, error);
	await clock.advance(Duration.ZERO);
	expect(() => ordered.tryNextItem()).toThrow(error);
	ordered.update({ ranges: [{ start: 10n }] });
	await clock.advance(Duration.ZERO);
	expect(ordered.tryNextItem()?.group?.start).toBe(10n);
});

/**
 * As above through an inner front: the inner front's copy refusing reaches the outer front as a
 * refusal, not the track's end. Mirrors the Rust `a_nested_fronts_held_group_waits_behind_its_copys_refusal`.
 */
test("a nested front's read recovers from its inner copy's range refusal", async () => {
	const { clock } = manual();
	const front = new Front();
	const inner = new Front();
	const source = new BroadcastProducer();
	const handle = source.consume();
	const ta = copy(source);
	const requests = ta.producer.requests();
	ta.write(10n);
	inner.serve(handle);
	front.serve(inner.consumer);
	// Time 5 lies before every group held, so the copy looks it up.
	const ordered = front.consumer
		.track("seq")
		.subscribe({ ranges: [{ start: 5n, end: 6n }, { start: 10n }] })
		.ordered();
	defer(() => {
		requests.close();
		ordered.close();
		front.consumer.close();
		inner.consumer.close();
		handle.close();
		source.close();
	});
	await clock.advance(Duration.ZERO);
	expect(ordered.tryNextItem()).toBeUndefined();
	const fill = await requests.requestedFill();
	const error = new StreamError(StreamCode.Old);
	fill?.refuseGroups(fill.start, fill.end ?? 10n, error);
	await clock.advance(Duration.ZERO);
	expect(() => ordered.tryNextItem()).toThrow(error);
	ordered.update({ ranges: [{ start: 10n }] });
	await clock.advance(Duration.ZERO);
	expect(ordered.tryNextItem()?.group?.start).toBe(10n);
});

/**
 * A front's held group the ranges cover goes out before its serving copy's fatal abort, which the
 * next read reports. Mirrors the Rust `a_fronts_held_group_goes_out_before_its_copys_fatal_abort`.
 */
test("a front's held group goes out before its serving copy's fatal abort", async () => {
	const { clock } = manual();
	const front = new Front();
	const source = new BroadcastProducer();
	const handle = source.consume();
	const ta = copy(source);
	hooks.receiveTrack(ta.producer);
	ta.write(0n);
	hooks.dropTrackGroups(ta.producer, 1n, 2n, { reason: "drop" });
	ta.write(2n);
	front.serve(handle);
	const ordered = front.consumer
		.track("seq")
		.subscribe({ ranges: [{ start: 0n }] })
		.ordered();
	defer(() => {
		ordered.close();
		front.consumer.close();
		handle.close();
		source.close();
	});
	await clock.advance(Duration.ZERO);
	expect(ordered.tryNextItem()?.group?.start).toBe(0n);
	// Group 2 is held behind the gap.
	expect(ordered.tryNextItem()).toMatchObject({ kind: "gap", start: 1n, end: 2n });
	const error = new StreamError(StreamCode.FrameTooLarge);
	hooks.abortTrack(ta.producer, error);
	expect(ordered.tryNextItem()?.group?.start).toBe(2n);
	await expect(ordered.nextItem()).rejects.toBe(error);
});

/**
 * As above, beside a range still waiting on a group past the live edge: the raised start's backfill
 * is asked without waiting for that range to place. Mirrors the Rust
 * `a_backfill_places_a_raised_start_beside_a_waiting_range`.
 */
test("a backfill places a raised start beside a waiting range", async () => {
	const { clock } = manual();
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [ta, tb] = sources.map(copy);
	ta.write(6n);
	ta.write(8n);
	front.serve(handles[0]);
	const sub = front.consumer.track("seq").subscribe({ ranges: [{ start: 8n }] });
	defer(() => {
		sub.close();
		front.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([8n]);
	front.serve(handles[1]);
	await clock.advance(Duration.ZERO);
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
	sub.update({
		ranges: [{ start: 7n, end: 8n }, { start: 20n }],
	});
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([]);
	for (const key of [6n, 8n]) tb.write(key);
	await clock.advance(Duration.ZERO);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([6n]);
	expect(hooks.servingResolved(sub)[0]?.start).toBe(6n);
});

/**
 * As above, for a range that ends past the resume point: the backfill, capped under it, places only
 * the start, and the read ends at the range's own end. Mirrors the Rust
 * `a_backfill_places_a_raised_start_under_an_end_past_the_resume_point`.
 */
test("a backfill places a raised start under an end past the resume point", async () => {
	const { clock } = manual();
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [ta, tb] = sources.map(copy);
	ta.write(6n);
	ta.write(8n);
	front.serve(handles[0]);
	const sub = front.consumer.track("seq").subscribe({ ranges: [{ start: 8n }] });
	defer(() => {
		sub.close();
		front.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([8n]);
	front.serve(handles[1]);
	await clock.advance(Duration.ZERO);
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
	sub.update({ ranges: [{ start: 7n, end: 9n }] });
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([]);
	for (const key of [9n, 8n, 6n]) tb.write(key);
	hooks.skipTrackGroups(tb.producer, 7n, 8n);
	await clock.advance(Duration.ZERO);
	await clock.advance(Duration.ZERO);
	expect(drain(sub).sort()).toEqual([6n, 9n]);
	expect(hooks.servingResolved(sub)[0]).toMatchObject({ start: 6n, end: 10n });
	expect(await sub.recvGroup()).toBeUndefined();
});

/**
 * A reader of groups 6 and 8 switched to a received route that holds only group 8, with the rest
 * skipped, then edited to `ranges`: every group from 6 up to the resume point is read or skipped,
 * but only the new route's answer says where a range from 6 starts. A read waits for a group
 * before that answer.
 */
async function owedStart(ranges: track.Range[]) {
	const { clock } = manual();
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [ta, tb] = sources.map(copy);
	hooks.receiveTrack(tb.producer);
	for (const key of [6n, 8n]) ta.write(key);
	front.serve(handles[0]);
	const sub = front.consumer.track("seq").subscribe({ ranges: [{ start: 6n }] });
	defer(() => {
		sub.close();
		front.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	expect(drain(sub).sort()).toEqual([6n, 8n]);
	tb.write(8n);
	hooks.skipTrackGroups(tb.producer, 0n, 6n);
	hooks.skipTrackGroups(tb.producer, 7n, 8n);
	front.serve(handles[1]);
	await clock.advance(Duration.ZERO);
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
	await clock.advance(Duration.ZERO);
	sub.update({ ranges });
	const read = { ended: false, group: undefined as bigint | undefined };
	// Waiting before the route answers.
	const pending = sub.recvGroup().then((group) => {
		read.ended = group === undefined;
		read.group = group?.start;
	});
	const flush = async () => {
		for (let i = 0; i < 4; i++) await clock.advance(Duration.ZERO);
	};
	await flush();
	return { front, sub, tb, read, pending, flush };
}

/**
 * A waiting read keeps the backfill that places its range until the route answers, though no group
 * is left to land on it.
 */
test("a waiting read keeps the backfill that places its range", async () => {
	const { sub, tb, read, pending, flush } = await owedStart([{ start: 6n, end: 7n }]);
	expect(read.ended).toBe(false);
	expect(askedFor(tb.producer, 6n)).toBe(true);
	hooks.timeStarts(tb.producer, [[6n, 6n]]);
	await flush();
	expect(hooks.servingResolved(sub)[0]?.start).toBe(6n);
	expect(read.ended).toBe(true);
	await pending;
});

/** As above, beside a range still waiting for its first group, which the read then hands out. */
test("a waiting read keeps the backfill that places its range beside a waiting range", async () => {
	const { sub, tb, read, pending, flush } = await owedStart([{ start: 6n, end: 7n }, { start: 20n }]);
	expect(askedFor(tb.producer, 6n)).toBe(true);
	hooks.timeStarts(tb.producer, [[6n, 6n]]);
	await flush();
	expect(hooks.servingResolved(sub)[0]?.start).toBe(6n);
	expect(read).toEqual({ ended: false, group: undefined });
	hooks.timeStarts(tb.producer, [[20n, 20n]]);
	tb.write(20n);
	await flush();
	expect(read.group).toBe(20n);
	await pending;
});

/**
 * The route answers that the range starts at or past where the reader resumed, as one no longer
 * holding group 6 would: the range is empty, so the read ends, though the track goes on. Mirrors the
 * Rust `a_bounded_range_starting_past_the_resume_point_ends_the_read`.
 */
test.each([8n, 9n])("a bounded range starting past the resume point ends the read (at %p)", async (start) => {
	const { sub, tb, read, pending, flush } = await owedStart([{ start: 6n, end: 7n }]);
	expect(read.ended).toBe(false);
	hooks.timeStarts(tb.producer, [[6n, start]]);
	await flush();
	expect(hooks.servingResolved(sub)[0]).toMatchObject({ start, end: start });
	expect(read.ended).toBe(true);
	await pending;
});

/**
 * As above, beside a range from 20, open or bounded, which the backfill capped below it leaves
 * unplaced: no group between the two is handed out. Mirrors the Rust
 * `a_bounded_range_starting_past_the_resume_point_is_empty_beside_another`.
 */
test.each([
	[8n, { start: 20n }],
	[8n, { start: 20n, end: 21n }],
	[9n, { start: 20n }],
	[9n, { start: 20n, end: 21n }],
])("a bounded range starting past the resume point is empty beside another (at %p, %p)", async (start, beside) => {
	const { sub, tb, read, pending, flush } = await owedStart([{ start: 6n, end: 7n }, beside]);
	hooks.timeStarts(tb.producer, [[6n, start]]);
	await flush();
	expect(hooks.servingResolved(sub)[0]?.start).toBe(start);
	expect(hooks.servingResolved(sub)[1]).toBeUndefined();
	tb.write(10n);
	await flush();
	expect(read).toEqual({ ended: false, group: undefined });
	hooks.timeStarts(tb.producer, [
		[6n, start],
		[20n, 20n],
	]);
	tb.write(20n);
	await flush();
	expect(read.group).toBe(20n);
	await pending;
});

/**
 * As above, for a range edited in while a backfill of the gap at 3 already covers it. Mirrors the
 * Rust `a_gap_backfill_places_a_range_starting_past_the_resume_point`.
 */
test.each([
	[8n, false],
	[8n, true],
	[9n, false],
	[9n, true],
])("a gap backfill places a range starting past the resume point (at %p, skipped: %p)", async (start, skipped) => {
	const { clock } = manual();
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [ta, tb] = sources.map(copy);
	for (const { producer } of [ta, tb]) {
		hooks.receiveTrack(producer);
		hooks.proveTrack(producer);
	}
	hooks.timeStarts(ta.producer, [[2n, 2n]]);
	for (const key of [2n, 6n, 8n]) ta.write(key);
	front.serve(handles[0]);
	const sub = front.consumer.track("seq").subscribe({ ranges: [{ start: 2n }] });
	defer(() => {
		sub.close();
		front.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	const flush = async () => {
		for (let i = 0; i < 4; i++) await clock.advance(Duration.ZERO);
	};
	await flush();
	expect(drain(sub).sort()).toEqual([2n, 6n, 8n]);
	tb.write(8n);
	front.serve(handles[1]);
	await flush();
	expect(drain(sub)).toEqual([]);
	expect(askedFor(tb.producer, 3n)).toBe(true);
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
	await flush();
	expect(drain(sub)).toEqual([]);
	if (skipped) hooks.skipTrackGroups(tb.producer, 7n, 8n);
	sub.update({ ranges: [{ start: 6n, end: 7n }] });
	await flush();
	expect(drain(sub)).toEqual([]);
	expect(hooks.servingResolved(sub)[0]).toBeUndefined();
	hooks.timeStarts(tb.producer, [[6n, start]]);
	await flush();
	expect(drain(sub)).toEqual([]);
	expect(hooks.servingResolved(sub)[0]?.start).toBe(start);
	expect(await sub.recvGroup()).toBeUndefined();
});

/**
 * A replaced route capped below a range says nothing of where it starts, whatever it answers: the
 * range waits for the route now serving, which places it. Mirrors the Rust
 * `a_replaced_route_capped_below_a_range_leaves_it_unplaced`.
 */
test("a replaced route capped below a range leaves it unplaced", async () => {
	const { clock } = manual();
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [ta, tb] = sources.map(copy);
	for (const { producer } of [ta, tb]) hooks.receiveTrack(producer);
	ta.write(4n);
	front.serve(handles[0]);
	const sub = front.consumer.track("seq").subscribe({ ranges: [{ start: 4n }] });
	defer(() => {
		sub.close();
		front.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	const flush = async () => {
		for (let i = 0; i < 4; i++) await clock.advance(Duration.ZERO);
	};
	await flush();
	expect(drain(sub)).toEqual([4n]);
	// Still read from the replaced route, so it stays subscribed.
	const open = ta.write(5n, 1, false);
	await flush();
	const held = defined(await sub.recvGroup());
	expect(held.start).toBe(5n);
	front.serve(handles[1]);
	await flush();
	expect(drain(sub)).toEqual([]);
	sub.update({ ranges: [{ start: 10n, end: 11n }] });
	await flush();
	expect(drain(sub)).toEqual([]);
	hooks.timeStarts(ta.producer, [[10n, 12n]]);
	await flush();
	expect(drain(sub)).toEqual([]);
	expect(hooks.servingResolved(sub)[0]).toBeUndefined();
	hooks.timeStarts(tb.producer, [[10n, 11n]]);
	tb.write(11n);
	await flush();
	expect(drain(sub)).toEqual([11n]);
	expect(hooks.servingResolved(sub)[0]?.start).toBe(11n);
	expect(await sub.recvGroup()).toBeUndefined();
	open.finish();
});

/** As above, when the track closes before the route answers: a closed copy places nothing more. */
test("a waiting read ends once the track of the backfill placing its range finishes", async () => {
	const { tb, read, pending, flush } = await owedStart([{ start: 6n, end: 7n }]);
	expect(askedFor(tb.producer, 6n)).toBe(true);
	expect(read.ended).toBe(false);
	tb.producer.finish();
	await flush();
	expect(read.ended).toBe(true);
	expect(askedFor(tb.producer, 6n)).toBe(false);
	await pending;
});

/** As above, when the route fails: the next one is asked to place the range. */
test("a waiting read has the next route place its range once a route fails", async () => {
	const { front, sub, tb, read, pending, flush } = await owedStart([{ start: 6n, end: 7n }]);
	const source = new BroadcastProducer();
	const handle = source.consume();
	defer(() => {
		handle.close();
		source.close();
	});
	const tc = copy(source);
	hooks.receiveTrack(tc.producer);
	hooks.abortTrack(tb.producer, new StreamError(StreamCode.SessionClosed));
	front.serve(handle);
	await flush();
	expect(read.ended).toBe(false);
	expect(askedFor(tc.producer, 6n)).toBe(true);
	tc.write(8n);
	hooks.skipTrackGroups(tc.producer, 7n, 8n);
	hooks.timeStarts(tc.producer, [[6n, 6n]]);
	await flush();
	expect(hooks.servingResolved(sub)[0]?.start).toBe(6n);
	expect(read.ended).toBe(true);
	await pending;
});

/**
 * As a backfill placing a raised start under an end past the resume point, with the received
 * replacement behind an inner front: the backfill through it places the start as a plain copy's
 * would, so the read ends once the range is read. Mirrors the Rust
 * `a_raised_start_behind_an_inner_front_places_through_it`.
 */
test("a raised start behind an inner front places through it", async () => {
	const { clock } = manual();
	const front = new Front();
	const inner = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [ta, tb] = sources.map(copy);
	hooks.receiveTrack(tb.producer);
	ta.write(6n);
	ta.write(8n);
	front.serve(handles[0]);
	const sub = front.consumer.track("seq").subscribe({ ranges: [{ start: 8n }] });
	defer(() => {
		sub.close();
		front.consumer.close();
		inner.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([8n]);
	inner.serve(handles[1]);
	front.serve(inner.consumer);
	await clock.advance(Duration.ZERO);
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
	sub.update({ ranges: [{ start: 7n, end: 7n }] });
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([]);
	const read: bigint[] = [];
	for (const key of [6n, 7n, 8n, 9n]) {
		tb.write(key);
		await clock.advance(Duration.ZERO);
		await clock.advance(Duration.ZERO);
		read.push(...drain(sub));
	}
	expect(read).toEqual([7n]);
	expect(hooks.servingResolved(sub)[0]).toMatchObject({ start: 7n, end: 8n });
	expect(await sub.recvGroup()).toBeUndefined();
});

/**
 * A backfill through an inner front waits on a copy that front replaced, not only on its serving copy:
 * the replaced copy still lands a late group under its bound that the serving copy, whose feed starts
 * past it, never will. Mirrors the Rust `a_backfill_through_an_inner_front_waits_on_a_copy_it_replaced`.
 */
test("a backfill through an inner front waits on a copy it replaced", async () => {
	const { clock } = manual();
	const front = new Front();
	const inner = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [ta, tb, tc] = sources.map(timedCopy);
	for (const t of [ta, tb, tc]) hooks.receiveTrack(t.producer);
	const delay = { max: Duration.millis(3_600_000) };
	ta.write(6n);
	ta.write(8n);
	front.serve(handles[0]);
	const sub = front.consumer.track("seq").subscribe(withMax({ delay }));
	defer(() => {
		sub.close();
		front.consumer.close();
		inner.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([8n, 6n]);
	tb.write(6n);
	tb.write(8n);
	inner.serve(handles[1]);
	front.serve(inner.consumer);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([]);
	// The late group 7 is asked of the inner front.
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([]);

	// The inner front moves on to a copy whose feed starts past the gap.
	hooks.startTrack(tc.producer, { start: 9n });
	tc.write(9n);
	inner.serve(handles[2]);
	await clock.advance(Duration.ZERO);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([9n]);

	tb.write(7n);
	await clock.advance(Duration.ZERO);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([7n]);
});

/**
 * A reader whose time start no copy placed at a group yet keeps a replaced copy that may still land
 * the group holding that time, as a plain cursor on the logical track reads it. Mirrors the Rust
 * `an_unplaced_time_start_waits_on_a_replaced_copy`.
 */
test("an unplaced time start waits on a replaced copy", async () => {
	const { clock } = manual();
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [tb, tc] = sources.map(copy);
	for (const t of [tb, tc]) hooks.receiveTrack(t.producer);
	front.serve(handles[0]);
	const sub = front.consumer.track("seq").subscribe({ ranges: [{ start: 7n, end: 7n }] });
	defer(() => {
		sub.close();
		front.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	tb.write(8n);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([]);

	hooks.startTrack(tc.producer, { start: 9n });
	tc.write(9n);
	front.serve(handles[1]);
	await clock.advance(Duration.ZERO);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([]);

	const read: bigint[] = [];
	for (const key of [6n, 7n]) {
		tb.write(key);
		await clock.advance(Duration.ZERO);
		await clock.advance(Duration.ZERO);
		read.push(...drain(sub));
	}
	expect(read).toEqual([7n]);
	expect(hooks.servingResolved(sub)[0]).toMatchObject({ start: 7n, end: 8n });
	expect(await sub.recvGroup()).toBeUndefined();
});

/**
 * As above, with no group at the time: the replaced copy declares it skipped, so the group holding
 * the time starts below it, and the reader waits for that group, as a plain cursor does. Once read,
 * the skipped group is waited for on no copy, whether or not the serving copy's START lies past it.
 * Mirrors the Rust `an_unplaced_time_start_waits_below_its_time_on_a_replaced_copy`.
 */
for (const started of [true, false]) {
	test(`an unplaced time start waits below its time on a replaced copy (started: ${started})`, async () => {
		const { clock } = manual();
		const front = new Front();
		const sources = [new BroadcastProducer(), new BroadcastProducer()];
		const handles = sources.map((source) => source.consume());
		const [tb, tc] = sources.map(copy);
		for (const t of [tb, tc]) hooks.receiveTrack(t.producer);
		front.serve(handles[0]);
		const sub = front.consumer.track("seq").subscribe({ ranges: [{ start: 7n, end: 7n }] });
		defer(() => {
			sub.close();
			front.consumer.close();
			for (const handle of handles) handle.close();
			for (const source of sources) source.close();
		});
		await clock.advance(Duration.ZERO);
		tb.write(8n);
		if (started) hooks.startTrack(tc.producer, { start: 9n });
		tc.write(9n);
		front.serve(handles[1]);
		await clock.advance(Duration.ZERO);
		hooks.skipTrackGroups(tb.producer, 7n, 8n);
		await clock.advance(Duration.ZERO);
		await clock.advance(Duration.ZERO);
		expect(drain(sub)).toEqual([]);

		tb.write(6n);
		await clock.advance(Duration.ZERO);
		await clock.advance(Duration.ZERO);
		expect(drain(sub)).toEqual([6n]);
		expect(hooks.servingResolved(sub)[0]).toMatchObject({ start: 6n, end: 8n });
		expect(await sub.recvGroup()).toBeUndefined();
	});
}

/**
 * As an unplaced time start waiting on a replaced copy, for an outer front's backfill through an
 * inner front: the inner front's reader is the one whose time start is unplaced when it replaces its
 * copy. Mirrors the Rust
 * `a_backfill_through_an_inner_front_waits_on_a_copy_replaced_before_placing`.
 */
test("a backfill through an inner front waits on a copy replaced before placing", async () => {
	const { clock } = manual();
	const front = new Front();
	const inner = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [ta, tb, tc] = sources.map(copy);
	for (const t of [ta, tb, tc]) hooks.receiveTrack(t.producer);
	ta.write(6n);
	ta.write(8n);
	front.serve(handles[0]);
	const sub = front.consumer.track("seq").subscribe({ ranges: [{ start: 8n }] });
	defer(() => {
		sub.close();
		front.consumer.close();
		inner.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([8n]);
	inner.serve(handles[1]);
	front.serve(inner.consumer);
	await clock.advance(Duration.ZERO);
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
	sub.update({ ranges: [{ start: 7n, end: 7n }] });
	await clock.advance(Duration.ZERO);
	tb.write(8n);
	await clock.advance(Duration.ZERO);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([]);

	// The inner front moves on to a copy whose feed starts past the time.
	hooks.startTrack(tc.producer, { start: 9n });
	tc.write(9n);
	inner.serve(handles[2]);
	await clock.advance(Duration.ZERO);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([]);

	const read: bigint[] = [];
	for (const key of [6n, 7n]) {
		tb.write(key);
		await clock.advance(Duration.ZERO);
		await clock.advance(Duration.ZERO);
		read.push(...drain(sub));
	}
	expect(read).toEqual([7n]);
	expect(hooks.servingResolved(sub)[0]).toMatchObject({ start: 7n, end: 8n });
	expect(await sub.recvGroup()).toBeUndefined();
});

/**
 * A backfill's group that a range already placed holds goes out though another range still waits on
 * its anchors. Mirrors the Rust `a_backfill_group_a_placed_range_holds_goes_out_beside_a_waiting_range`.
 */
test("a backfill group a placed range holds goes out beside a waiting range", async () => {
	const { clock } = manual();
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [ta, tb] = sources.map(copy);
	hooks.receiveTrack(tb.producer);
	ta.write(6n);
	ta.write(8n);
	front.serve(handles[0]);
	const sub = front.consumer.track("seq").subscribe({ ranges: [{ start: 8n }] });
	defer(() => {
		sub.close();
		front.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([8n]);
	front.serve(handles[1]);
	await clock.advance(Duration.ZERO);
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
	sub.update({ ranges: [{ start: 7n }] });
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([]);
	tb.write(7n);
	await clock.advance(Duration.ZERO);
	// A range whose start waits on a group still to land leaves the window pending.
	sub.update({ ranges: [{ start: 7n }, { start: 9n }] });
	await clock.advance(Duration.ZERO);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([7n]);
});

/**
 * As a backfill placing a time start its serving copy raised, with the group holding the time still
 * to land when the backfill learns no group sits between it and the resume point: the backfill is
 * kept for it, below where it was asked from.
 */
test("a backfill waits for the group holding a time under its floor", async () => {
	const { clock } = manual();
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [ta, tb] = sources.map(copy);
	const from = (time: bigint) => ({ ranges: [{ start: time }] });
	ta.write(6n);
	ta.write(8n);
	tb.write(8n);
	front.serve(handles[0]);
	const sub = front.consumer.track("seq").subscribe(from(8n));
	defer(() => {
		sub.close();
		front.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([8n]);
	front.serve(handles[1]);
	tb.write(9n);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([9n]);
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
	sub.update(from(7n));
	hooks.skipTrackGroups(tb.producer, 7n, 8n);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([]);
	tb.write(10n);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([10n]);
	tb.write(6n);
	await clock.advance(Duration.ZERO);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([6n]);
});

/**
 * A group below the replacement's resume point that the reader never got is asked of the new
 * route, as one cursor on the logical track would still get it late.
 */
/**
 * A gap that stays open across route flaps keeps one backfill per distinct route: a later resume
 * point widens the route's backfill rather than asking again.
 */
test("route flaps keep one backfill per distinct route", async () => {
	const { clock } = manual();
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const tracks = sources.map(copy);
	front.serve(handles[0]);
	const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
	const subscribed = tracks.map((track) => spyOn(track.producer, "subscribe"));
	defer(() => {
		for (const spy of subscribed) spy.mockRestore();
		sub.close();
		front.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	for (let round = 1; round < 24; round++) {
		front.serve(handles[round % 2]);
		await clock.advance(Duration.ZERO);
		// Every odd group never lands, so every resume point leaves a gap.
		tracks[round % 2].write(BigInt(round * 2));
		await clock.advance(Duration.ZERO);
		expect(drain(sub)).toEqual([BigInt(round * 2)]);
	}
	// Each route's one backfill. Its own copy is asked again only once a cap drained it, before
	// the flaps settle on returning to the copy each route holds.
	for (const spy of subscribed) {
		const backfills = spy.mock.calls.filter(([asked]) => asked?.ranges?.some((range) => range.end !== undefined));
		expect(backfills.length).toBe(1);
		expect(spy.mock.calls.length).toBeLessThanOrEqual(3);
	}
	tracks[1].write(1n);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([1n]);
});

test("a late group on a drained serving copy is read", async () => {
	const { clock } = manual();
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [ta, tb] = sources.map(copy);
	hooks.receiveTrack(ta.producer);
	hooks.receiveTrack(tb.producer);
	front.serve(handles[0]);
	const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
	defer(() => {
		sub.close();
		front.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	ta.write(0n);
	expect(drain(sub)).toEqual([0n]);
	ta.write(2n);
	// The replaced copy, capped at 2, may still deliver 1, which the new route is asked for.
	front.serve(handles[1]);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([2n]);
	tb.write(3n);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([3n]);
	tb.producer.finish();
	const next = sub.recvGroup();
	expect(await isPending(next)).toBe(true);
	tb.write(1n);
	await clock.advance(Duration.ZERO);
	expect((await next)?.start).toBe(1n);
});

// A range added behind a resumed reader caught up at the live edge hands out the older group its
// route delivers after the update, though the reader's budget folded that gap before any range held
// it. Mirrors the Rust `a_range_added_behind_a_caught_up_resumed_read_hands_out_what_arrives_later`.
test("a range added behind a caught-up resumed read hands out what arrives later", async () => {
	const { clock } = manual();
	const front = new Front();
	const source = new BroadcastProducer();
	const handle = source.consume();
	const ta = copy(source);
	hooks.receiveTrack(ta.producer);
	front.serve(handle);
	const sub = hooks.serves(front.consumer.track("seq").subscribe(joining(Duration.ZERO)));
	defer(() => {
		sub.close();
		front.consumer.close();
		handle.close();
		source.close();
	});
	await clock.advance(Duration.ZERO);
	ta.write(5n);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([5n]);
	ta.write(6n);
	ta.write(7n);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([7n]);
	sub.update({ ranges: [...(joining(Duration.ZERO).ranges ?? []), { start: 3n, end: 3n }] });
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([]);
	ta.write(3n);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([3n]);
});

test("a late group on a drained serving copy is peeked as the take hands it out", async () => {
	const { clock } = manual();
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [ta, tb] = sources.map(copy);
	hooks.receiveTrack(ta.producer);
	hooks.receiveTrack(tb.producer);
	front.serve(handles[0]);
	const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
	defer(() => {
		sub.close();
		front.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	ta.write(0n);
	ta.write(2n);
	front.serve(handles[1]);
	await clock.advance(Duration.ZERO);
	tb.write(3n);
	tb.write(5n);
	tb.producer.finish();
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([5n, 3n, 2n, 0n]);
	// The serving copy ran out; a group landing on it late is what the next take hands out.
	tb.write(4n);
	await clock.advance(Duration.ZERO);
	expect(hooks.peekGroup(sub, false)).toBe(4n);
	expect(drain(sub)).toEqual([4n]);
});

// A replacement that ends cleanly before delivering any group doesn't end the read while the
// replaced copy may still deliver a group the reader lacks under its cap.
test("a replacement ending before any group waits for the replaced copy's late group", async () => {
	const { clock } = manual();
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [ta, tb] = sources.map(copy);
	// The old route's groups may land late; the new route's local track is complete once it ends.
	hooks.receiveTrack(ta.producer);
	front.serve(handles[0]);
	const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
	defer(() => {
		sub.close();
		front.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	ta.write(0n);
	ta.write(2n);
	expect(drain(sub).sort()).toEqual([0n, 2n]);
	// Group 1 is still in flight on the old route, capped at 2.
	front.serve(handles[1]);
	await clock.advance(Duration.ZERO);
	tb.producer.finishAt({ group: 3n, frame: 0 });
	await clock.advance(Duration.ZERO);
	const next = sub.recvGroup();
	expect(await isPending(next)).toBe(true);
	ta.write(1n);
	await clock.advance(Duration.ZERO);
	expect((await next)?.start).toBe(1n);
});

// The switch's backfill waits on a fill the finished new route's handler still owes, rather
// than counting as drained while the fill is out.
test("a backfill waits on a fill the finished route still owes", async () => {
	const { clock } = manual();
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [ta, tb] = sources.map(copy);
	const requests = tb.producer.requests();
	const fills: track.FillGroups[] = [];
	void (async () => {
		for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill()) {
			// The replacement asks for the group containing the reader's newest group's start, which
			// this route never held.
			if (fill.floor < fill.start) fill.close();
			else fills.push(fill);
		}
	})();
	tb.write(6n);
	tb.producer.finish();
	front.serve(handles[0]);
	const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
	defer(() => {
		requests.close();
		sub.close();
		front.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	ta.write(5n);
	expect(drain(sub)).toEqual([5n]);
	front.serve(handles[1]);
	await clock.advance(Duration.ZERO);
	// The route's handler first answers where the reader's newest group falls on it.
	expect(drain(sub)).toEqual([]);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([6n]);
	await clock.advance(Duration.ZERO);
	expect(fills.length).toBeGreaterThan(0);
	expect(drain(sub)).toEqual([]);
	expect(sub.closed.peek()).toBeUndefined();
	// Only group 2 is in the route's history.
	for (const fill of fills) {
		for (let key = fill.wanted(); key !== undefined; key = fill.wanted()) {
			if (key !== 2n) {
				fill.dropGroups(key, key + 1n);
				continue;
			}
			const group = defined(fill.accept(key));
			group.writeFrame({ payload: enc.encode("2.0"), timestamp: Timestamp.unscaled(group.start) });
			group.finish();
		}
		fill.close();
	}
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([2n]);
});

test("a routed source start follows the serving copy and its subscriber floor", async () => {
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	hooks.receiveTrack(ta.producer);
	hooks.receiveTrack(tb.producer);
	hooks.startTrack(ta.producer, { start: 1n });
	hooks.startTrack(tb.producer, { start: 5n, requested: 3n });
	const front = new Front();
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe({ ranges: [{ start: 3n }] });
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	expect(hooks.sourceStart(sub)).toBe(3n);
	const subscribed = tb.producer.subscription.changed();
	front.serve(b.consume());
	await subscribed;
	expect(hooks.sourceStart(sub)).toBe(5n);
});

test("a routed reader serves its live join as the serving copy resolves it", async () => {
	const a = new BroadcastProducer();
	const ta = copy(a);
	for (let key = 0n; key < 5n; key++) ta.write(key);
	const front = new Front();
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe({ ranges: [{ ...LATEST, end: 5n }] });
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
	});
	await settle();
	// The copy holds the groups the join starts among, so it starts at the latest one.
	expect(hooks.servingEnd(sub)).toBe(6n);
	expect(hooks.servingRuns(sub, 0n, 10n)).toEqual([{ start: 4n, end: 6n }]);
});

// A switch asks the next copy for a live join the serving copy placed as that join, placed at the
// boundary past what the reader holds, so its groups still go stale past its max there and nothing
// below the boundary is asked again. Mirrors the Rust `a_switch_asks_a_placed_live_join_with_its_max`.
test("a switch asks a placed live join with its max", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const first = copy(a);
	const next = copy(b);
	hooks.receiveTrack(first.producer);
	hooks.receiveTrack(next.producer);
	front.serve(a.consume());
	const hour = Duration.secs(3600);
	const live = front.consumer.track("seq").subscribe(joining(hour));
	defer(() => {
		live.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	first.write(64n);
	await settle();
	expect(drain(live)).toEqual([64n]);
	first.write(66n);
	await settle();
	expect(drain(live)).toEqual([66n]);

	front.serve(b.consume());
	await settle();
	const asked = hooks.requested(next.producer).peek();
	expect(asked?.ranges).toEqual([{ start: { live: { min: null, max: hour } } }]);
	// At the group the reader was in, as Rust's: JS asks it whole, with no frame to resume at.
	expect(asked?.placed).toEqual(new Map([[0, 66n]]));
});

// A front's reader subscribes to a copy only once a route serves it, which may be after the copy's
// upstream answered an earlier live join: the copy keeps that answer, so it places the reader without
// asking again.
test("a front's reader places a live join from an answer its copy recorded before subscribing", async () => {
	const a = new BroadcastProducer();
	const ta = copy(a);
	hooks.receiveTrack(ta.producer);
	hooks.awaitEdge(ta.producer);
	for (let key = 0n; key < 5n; key++) ta.write(key);
	const front = new Front();
	const sub = front.consumer
		.track("seq")
		.subscribe({ ranges: [{ start: { live: { min: null, max: Duration.secs(10) } } }] });
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
	});
	hooks.reportOldest(ta.producer, { group: 3n });
	hooks.answerEdge(ta.producer);
	front.serve(a.consume());
	await settle();
	await settle();
	expect(drain(sub)).toEqual([4n, 3n]);
});

// A front's reader hears the answer of the route serving it: none while a failed route may be replaced,
// then the replacement's. Mirrors the Rust `a_front_reader_hears_each_routes_answer`.
test("a front reader hears each route's answer", async () => {
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const [ta, tb] = [copy(a), copy(b)];
	for (const { producer } of [ta, tb]) {
		hooks.receiveTrack(producer);
		hooks.awaitEdge(producer);
	}
	const front = new Front();
	const sub = front.consumer.track("seq").subscribe();
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	const first = sub.answered();
	expect(await isPending(first)).toBe(true);
	front.serve(a.consume());
	await settle();
	expect(await isPending(first)).toBe(true);
	hooks.answerEdge(ta.producer);
	expect(await first).toBeUndefined();

	front.serve(b.consume());
	await settle();
	const second = sub.answered();
	expect(await isPending(second)).toBe(true);
	hooks.reportedLargest(tb.producer, { group: 3n, frame: 0 }, false);
	hooks.answerEdge(tb.producer);
	expect(await second).toEqual({ group: 3n, frame: 0 });
});

// Mirrors the Rust `Reader::exhausted`: the serving copy judges the window from its resume point,
// and a group under it the local floor keeps out stays owed.
test("a bounded read through routes ends once its window is read, across a route change", async () => {
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	for (let key = 0n; key < 3n; key++) ta.write(key);
	const front = new Front();
	front.serve(a.consume());
	const sub = front.consumer
		.track("seq")
		.subscribe(withMax({ order: "ascending", delay: { max: null }, ranges: [{ start: 1n, end: 4n }] }));
	const floored = front.consumer
		.track("seq")
		.subscribe(withMax({ order: "ascending", delay: { max: null }, ranges: [{ start: 1n, end: 4n }] }))
		.withRange({ start: { included: 3n } });
	defer(() => {
		sub.close();
		floored.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	expect((await sub.recvGroup())?.start).toBe(1n);
	expect((await sub.recvGroup())?.start).toBe(2n);
	const pending = sub.recvGroup();
	expect(await Promise.race([pending, settle().then(() => "pending")])).toBe("pending");
	for (let key = 0n; key < 5n; key++) tb.write(key);
	front.serve(b.consume());
	expect((await pending)?.start).toBe(3n);
	expect((await sub.recvGroup())?.start).toBe(4n);
	// The track goes on, but the window is read.
	expect(await sub.recvGroup()).toBeUndefined();

	expect((await floored.recvGroup())?.start).toBe(3n);
	expect((await floored.recvGroup())?.start).toBe(4n);
	// Groups 1 and 2 are in range under the floor, which may still drop.
	const held = floored.recvGroup();
	expect(await Promise.race([held, settle().then(() => "pending")])).toBe("pending");
	floored.withRange({});
	expect((await held)?.start).toBe(1n);
	expect((await floored.recvGroup())?.start).toBe(2n);
	expect(await floored.recvGroup()).toBeUndefined();
});

test("a raised start owes no group past its range end after a route change", async () => {
	const { clock } = manual();
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const handles = sources.map((source) => source.consume());
	const [first] = sources.map(copy);
	for (const key of [8n, 10n]) first.write(key);
	front.serve(handles[0]);
	const sub = front.consumer.track("seq").subscribe({ ranges: [{ start: 8n }] });
	defer(() => {
		sub.close();
		front.consumer.close();
		for (const handle of handles) handle.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	expect(drain(sub).sort()).toEqual([10n, 8n]);
	front.serve(handles[1]);
	await clock.advance(Duration.ZERO);
	hooks.abortTrack(first.producer, new StreamError(StreamCode.SessionClosed));
	sub.update({ ranges: [{ start: 8n, end: 8n }] });
	let ended = false;
	const read = sub.recvGroup().then((group) => {
		ended = group === undefined;
	});
	await clock.advance(Duration.ZERO);
	await clock.advance(Duration.ZERO);
	expect(ended).toBe(true);
	await read;
});

/**
 * A group of the window under the serving copy's resume point that the local floor keeps out and
 * the publisher skipped is accounted for: the read ends once the rest is read. Mirrors the Rust
 * `a_skip_under_the_resume_point_the_local_floor_keeps_out_ends_the_read`.
 */
test("a skip under the resume point the local floor keeps out ends the read", async () => {
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	ta.write(0n);
	hooks.skipTrackGroups(ta.producer, 1n, 2n);
	ta.write(2n);
	const front = new Front();
	front.serve(a.consume());
	const sub = front.consumer
		.track("seq")
		.subscribe(withMax({ delay: { max: Duration.millis(3_600_000) }, ranges: [{ start: 0n, end: 3n }] }));
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	await settle();
	expect(drain(sub)).toEqual([2n, 0n]);
	tb.write(3n);
	front.serve(b.consume());
	sub.withRange({ start: { included: 2n }, end: { excluded: 4n } });
	await settle();
	expect(drain(sub)).toEqual([3n]);
	expect(await isPending(sub.recvGroup())).toBe(false);
	expect(await sub.recvGroup()).toBeUndefined();
});

/**
 * A kept-out key no copy ever declared anything for is asked of the serving route, here another
 * front: the ask reaches that front's own route, whose skip ends the read. Mirrors the Rust
 * `a_kept_out_key_is_asked_through_an_inner_front`.
 */
test("a kept-out key is asked through an inner front", async () => {
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	ta.write(0n);
	// A drop is no verdict on the track: another route may still carry the group.
	hooks.dropTrackGroups(ta.producer, 1n, 2n, { reason: "drop" });
	ta.write(2n);
	const front = new Front();
	front.serve(a.consume());
	const inner = new Front();
	const sub = front.consumer
		.track("seq")
		.subscribe(withMax({ delay: { max: Duration.millis(3_600_000) }, ranges: [{ start: 0n, end: 3n }] }));
	defer(() => {
		sub.close();
		front.consumer.close();
		inner.consumer.close();
		a.close();
		b.close();
	});
	await settle();
	expect(drain(sub)).toEqual([2n, 0n]);
	tb.write(3n);
	inner.serve(b.consume());
	front.serve(inner.consumer);
	sub.withRange({ start: { included: 2n }, end: { excluded: 4n } });
	await settle();
	expect(drain(sub)).toEqual([3n]);
	const ended = sub.recvGroup();
	expect(await isPending(ended)).toBe(true);
	expect(askedFor(tb.producer, 1n)).toBe(true);
	hooks.skipTrackGroups(tb.producer, 1n, 2n);
	expect(await ended).toBeUndefined();
});

/**
 * A gap the local floor keeps out only the start of, which the replaced copy skipped while still
 * held, is accounted for once that copy goes, though the copy still owed the rest of the gap: the
 * reader records the skip, so it needs no new ask. Mirrors the Rust
 * `a_skip_starting_a_gap_the_local_floor_keeps_out_ends_the_read`.
 */
test("a skip starting a gap the local floor keeps out ends the read", async () => {
	const { clock } = manual();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	ta.write(0n);
	hooks.skipTrackGroups(ta.producer, 1n, 2n);
	hooks.dropTrackGroups(ta.producer, 2n, 3n, { reason: "drop" });
	ta.write(3n);
	const front = new Front();
	front.serve(a.consume());
	// A live join reaching back to the oldest group, so the reader's budget bounds how long a replaced
	// copy is waited on.
	const sub = front.consumer
		.track("seq")
		.subscribe(withMax({ delay: { max: Duration.millis(3_600_000) }, ranges: [{ end: 4n }] }));
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([3n, 0n]);
	tb.write(4n);
	front.serve(b.consume());
	sub.withRange({ start: { included: 2n }, end: { excluded: 5n } });
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([4n]);
	// The replaced copy may still deliver 2.
	const ended = sub.recvGroup();
	expect(await isPending(ended)).toBe(true);
	// Past the grace a late group is waited for, the replaced copy has nothing more and goes.
	await clock.advance(Duration.millis(3_600_000));
	expect(await ended).toBeUndefined();
	expect(askedFor(tb.producer, 1n)).toBe(false);
});

/**
 * As above, with the kept-out start of the gap skipped in parts: the replaced copy knows one, the
 * serving copy the other, and neither knows it whole. The reader records the run they declare
 * together. Mirrors the Rust
 * `a_skip_split_between_a_replaced_and_the_serving_copy_ends_the_read`.
 */
test("a skip split between a replaced and the serving copy ends the read", async () => {
	const { clock } = manual();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	ta.write(0n);
	hooks.dropTrackGroups(ta.producer, 1n, 2n, { reason: "drop" });
	hooks.skipTrackGroups(ta.producer, 2n, 3n);
	hooks.dropTrackGroups(ta.producer, 3n, 4n, { reason: "drop" });
	ta.write(4n);
	const front = new Front();
	front.serve(a.consume());
	// A live join reaching back to the oldest group, so the reader's budget bounds how long a replaced
	// copy is waited on.
	const sub = front.consumer
		.track("seq")
		.subscribe(withMax({ delay: { max: Duration.millis(3_600_000) }, ranges: [{ end: 5n }] }));
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([4n, 0n]);
	hooks.skipTrackGroups(tb.producer, 1n, 2n);
	tb.write(5n);
	front.serve(b.consume());
	sub.withRange({ start: { included: 3n }, end: { excluded: 6n } });
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([5n]);
	// The replaced copy may still deliver 3.
	const ended = sub.recvGroup();
	expect(await isPending(ended)).toBe(true);
	await clock.advance(Duration.millis(3_600_000));
	expect(await ended).toBeUndefined();
});

/**
 * A kept-out key that only a copy since let go declared skipped stays skipped: the route keeps the
 * skip, so only the keys that copy dropped are asked of the serving route, and its answer ends the
 * read, as it ends one cursor's. Mirrors the Rust `a_kept_out_skip_a_let_go_copy_knew_stays_skipped`.
 */
test("a kept-out skip a let-go copy knew stays skipped", async () => {
	const { clock } = manual();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	ta.write(0n);
	hooks.dropTrackGroups(ta.producer, 1n, 2n, { reason: "drop" });
	hooks.skipTrackGroups(ta.producer, 2n, 3n);
	hooks.dropTrackGroups(ta.producer, 3n, 5n, { reason: "drop" });
	ta.write(5n);
	const front = new Front();
	front.serve(a.consume());
	const sub = front.consumer
		.track("seq")
		.subscribe(withMax({ delay: { max: Duration.millis(3_600_000) }, ranges: [{ start: 0n, end: 6n }] }));
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([5n, 0n]);
	tb.write(6n);
	front.serve(b.consume());
	sub.withRange({ start: { included: 3n }, end: { excluded: 7n } });
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([6n]);
	const ended = sub.recvGroup();
	// History waits on a replaced copy until it has nothing more: its route fails, so it goes,
	// and the new route answers the groups it dropped.
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
	hooks.skipTrackGroups(tb.producer, 3n, 5n);
	await clock.advance(Duration.ZERO);
	expect(await isPending(ended)).toBe(true);
	expect(askedFor(tb.producer, 1n)).toBe(true);
	// Only the drop is owed: the let-go copy's skip of 2 is the content's own.
	hooks.skipTrackGroups(tb.producer, 1n, 2n);
	expect(await ended).toBeUndefined();
});

/**
 * A kept-out key the asked copy's track forgot it was told is skipped, once the pool's idle window
 * passed, is asked of that copy's fills: the route answered it once and will not again unasked, and
 * the copy kept for the ask would otherwise stand for an answer it lost. Mirrors the Rust
 * `a_kept_out_skip_the_asked_copy_forgot_is_asked_again`.
 */
test("a kept-out skip the asked copy forgot is asked again", async () => {
	const { clock } = manual();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	ta.write(0n);
	hooks.dropTrackGroups(ta.producer, 1n, 5n, { reason: "drop" });
	ta.write(5n);
	const front = new Front();
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe({ ranges: [{ start: 0n, end: 6n }] });
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([5n, 0n]);
	tb.write(6n);
	front.serve(b.consume());
	sub.withRange({ start: { included: 5n }, end: { excluded: 7n } });
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([6n]);
	// Only now a source answers fills, so none stands in for the route's subscription above.
	const requests = tb.producer.requests();
	const fills: FillGroups[] = [];
	void (async () => {
		for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill()) fills.push(fill);
	})();
	const ended = sub.recvGroup();
	await clock.advance(Duration.millis(3_600_000));
	expect(await isPending(ended)).toBe(true);
	expect(askedFor(tb.producer, 1n)).toBe(true);
	// The copy's own miss of 5, which no budget makes stale, is asked of its fills and answered.
	expect(fills.map((fill) => [fill.start, fill.end])).toEqual([[5n, 6n]]);
	tb.write(5n);
	// The upstream answers part of what the reader asked.
	hooks.skipTrackGroups(tb.producer, 3n, 5n);
	await clock.advance(Duration.ZERO);
	expect(await isPending(ended)).toBe(true);
	const asked = fills.length;

	// Past the broadcast pool's idle window, the copy's track forgets that skip.
	await clock.advance(Duration.millis(60_000));
	hooks.skipTrackGroups(tb.producer, 1n, 3n);
	await clock.advance(Duration.ZERO);
	expect(await isPending(ended)).toBe(true);
	expect(fills.slice(asked).map((fill) => [fill.start, fill.end])).toEqual([[3n, 5n]]);
	hooks.skipTrackGroups(tb.producer, 3n, 5n);
	expect(await ended).toBeUndefined();
	requests.close();
});

/**
 * A single kept-out key the asked copy's track forgot, which its fill (a one-group FETCH on a
 * session) refuses, is given up as on one cursor, so the resumed read ends. An asked copy that is
 * another front's logical track asks its own serving copy and passes back what it gave up. Mirrors
 * the Rust `a_forgotten_kept_out_key_a_fill_refused_ends_the_resumed_read`.
 */
for (const nested of [false, true]) {
	test(`a forgotten kept-out key a fill refused ends the resumed read${nested ? " through an inner front" : ""}`, async () => {
		const { clock } = manual();
		const a = new BroadcastProducer();
		const b = new BroadcastProducer();
		const ta = copy(a);
		const tb = copy(b);
		ta.write(0n);
		hooks.dropTrackGroups(ta.producer, 1n, 5n, { reason: "drop" });
		ta.write(5n);
		const front = new Front();
		const inners: Front[] = [];
		const serve = (broadcast: BroadcastProducer) => {
			if (!nested) return front.serve(broadcast.consume());
			const inner = new Front();
			inner.serve(broadcast.consume());
			front.serve(inner.consumer);
			inners.push(inner);
		};
		serve(a);
		const sub = front.consumer.track("seq").subscribe({ ranges: [{ start: 0n, end: 6n }] });
		defer(() => {
			sub.close();
			front.consumer.close();
			for (const inner of inners) inner.consumer.close();
			a.close();
			b.close();
		});
		await clock.advance(Duration.ZERO);
		expect(drain(sub)).toEqual([5n, 0n]);
		tb.write(6n);
		tb.write(5n);
		serve(b);
		sub.withRange({ start: { included: 5n }, end: { excluded: 7n } });
		await clock.advance(Duration.ZERO);
		expect(drain(sub)).toEqual([6n]);
		const requests = tb.producer.requests();
		const fills: FillGroups[] = [];
		void (async () => {
			for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill())
				fills.push(fill);
		})();
		const ended = sub.recvGroup();
		await clock.advance(Duration.millis(3_600_000));
		expect(await isPending(ended)).toBe(true);
		expect(askedFor(tb.producer, 1n)).toBe(true);
		// The upstream answers all but 4, then the rest once the copy's track forgot it.
		hooks.skipTrackGroups(tb.producer, 4n, 5n);
		await clock.advance(Duration.ZERO);
		expect(await isPending(ended)).toBe(true);
		await clock.advance(Duration.millis(60_000));
		hooks.skipTrackGroups(tb.producer, 1n, 4n);
		await clock.advance(Duration.ZERO);
		expect(await isPending(ended)).toBe(true);
		expect(fills.map((fill) => [fill.start, fill.end])).toEqual([[4n, 5n]]);
		fills[0].refuseGroups(4n, 5n, new Error("not found"));
		expect(await ended).toBeUndefined();
		requests.close();
	});
}

/**
 * A kept-out key the serving route answers with a group stays owed, as on one cursor, and is asked
 * once: the copy asked for it stays, so the read waits without asking again, and a floor lowered
 * under it hands that group out. Mirrors the Rust `a_kept_out_group_is_asked_once_and_stays_owed`.
 */
test("a kept-out group is asked once and stays owed", async () => {
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	ta.write(0n);
	hooks.dropTrackGroups(ta.producer, 1n, 2n, { reason: "drop" });
	ta.write(2n);
	const front = new Front();
	front.serve(a.consume());
	const sub = front.consumer
		.track("seq")
		.subscribe(withMax({ delay: { max: Duration.millis(3_600_000) }, ranges: [{ start: 0n, end: 3n }] }));
	const subscribed = spyOn(tb.producer, "subscribe");
	defer(() => {
		subscribed.mockRestore();
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	await settle();
	expect(drain(sub)).toEqual([2n, 0n]);
	tb.write(3n);
	front.serve(b.consume());
	sub.withRange({ start: { included: 2n }, end: { excluded: 4n } });
	await settle();
	expect(drain(sub)).toEqual([3n]);
	const ended = sub.recvGroup();
	expect(await isPending(ended)).toBe(true);
	expect(askedFor(tb.producer, 1n)).toBe(true);
	const asks = subscribed.mock.calls.length;
	tb.write(1n);
	for (let poll = 0; poll < 4; poll++) {
		await settle();
		expect(await isPending(ended)).toBe(true);
	}
	expect(subscribed.mock.calls.length).toBe(asks);
	sub.withRange({ start: { included: 1n }, end: { excluded: 4n } });
	expect((await ended)?.start).toBe(1n);
	expect(await sub.recvGroup()).toBeUndefined();
});

/**
 * A window moved down again and again, each time over a key the cursor keeps out, keeps one copy
 * asked of the serving route past the budget, not one a move. Mirrors the Rust
 * `a_window_moved_down_under_the_local_floor_keeps_one_ask`.
 */
test("a window moved down under the cursor keeps one ask", async () => {
	const { clock } = manual();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	ta.write(10n);
	ta.write(11n);
	tb.write(12n);
	const front = new Front();
	front.serve(a.consume());
	const delay = { max: Duration.millis(3_600_000) };
	const sub = front.consumer.track("seq").subscribe(withMax({ delay, ranges: [{ start: 10n, end: 13n }] }));
	// The route's subscriptions not yet closed.
	const open = new Set<track.Subscriber>();
	const subscribe = tb.producer.subscribe.bind(tb.producer);
	const subscribed = spyOn(tb.producer, "subscribe").mockImplementation((options) => {
		const asked = subscribe(options);
		open.add(asked);
		const close = asked.close.bind(asked);
		asked.close = () => {
			open.delete(asked);
			close();
		};
		return asked;
	});
	defer(() => {
		subscribed.mockRestore();
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([11n, 10n]);
	front.serve(b.consume());
	sub.withRange({ start: { included: 10n }, end: { excluded: 13n } });
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([12n]);
	const ended = sub.recvGroup();
	for (let start = 9n; start >= 0n; start--) {
		// The route gets the group first, so the window's new start places there, kept out.
		tb.write(start);
		sub.update(withMax({ delay, ranges: [{ start, end: 13n }] }));
		await clock.advance(Duration.ZERO);
		expect(await isPending(ended)).toBe(true);
	}
	await clock.advance(Duration.millis(3_600_000));
	expect(await isPending(ended)).toBe(true);
	expect(askedFor(tb.producer, 0n)).toBe(true);
	// The serving copy's and the one ask's.
	expect(open.size).toBe(2);
});

/**
 * A skip known to a route an inner front replaced still ends the read once the outer front switches
 * away from the inner one too: from what the reader recorded, or else from the outer front's
 * serving route, asked again. Mirrors the Rust
 * `a_skip_behind_an_inner_switch_ends_the_read`.
 */
test("a skip behind an inner switch ends the read", async () => {
	const { clock } = manual();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const c = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	const tc = copy(c);
	ta.write(0n);
	hooks.skipTrackGroups(ta.producer, 1n, 2n);
	ta.write(2n);
	const inner = new Front();
	inner.serve(a.consume());
	const front = new Front();
	front.serve(inner.consumer);
	const sub = front.consumer
		.track("seq")
		.subscribe(withMax({ delay: { max: Duration.millis(3_600_000) }, ranges: [{ start: 0n, end: 4n }] }));
	defer(() => {
		sub.close();
		front.consumer.close();
		inner.consumer.close();
		a.close();
		b.close();
		c.close();
	});
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([2n, 0n]);
	tb.write(3n);
	inner.serve(b.consume());
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([3n]);
	tc.write(4n);
	front.serve(c.consume());
	sub.withRange({ start: { included: 2n }, end: { excluded: 5n } });
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([4n]);
	const ended = sub.recvGroup();
	await clock.advance(Duration.millis(3_600_000));
	// The route's answer, for a reader that asks.
	hooks.skipTrackGroups(tc.producer, 1n, 2n);
	expect(await ended).toBeUndefined();
});

/**
 * On one route, a group of the window that the local floor keeps out and the publisher skipped is
 * the serving copy's to account for: the read ends once the rest is read. Mirrors the Rust
 * `a_skip_under_the_local_floor_ends_a_single_route_read`.
 */
test("a skip under the local floor ends a single route read", async () => {
	const a = new BroadcastProducer();
	const ta = copy(a);
	hooks.skipTrackGroups(ta.producer, 0n, 1n);
	ta.write(1n);
	ta.write(2n);
	const front = new Front();
	front.serve(a.consume());
	const sub = front.consumer
		.track("seq")
		.subscribe(withMax({ delay: { max: Duration.millis(3_600_000) }, ranges: [{ start: 0n, end: 2n }] }))
		.withRange({ start: { included: 1n }, end: { excluded: 3n } });
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
	});
	await settle();
	expect(drain(sub)).toEqual([2n, 1n]);
	expect(await isPending(sub.recvGroup())).toBe(false);
	expect(await sub.recvGroup()).toBeUndefined();
});

/**
 * With overlapping ranges, a group the publisher skipped above the serving copy's resume point is
 * accounted for through either range, wherever an earlier copy placed the other. Mirrors the Rust
 * `a_skip_between_overlapping_placements_ends_the_read`.
 */
test("a skip between overlapping placements ends the read", async () => {
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	hooks.skipTrackGroups(ta.producer, 0n, 6n);
	ta.write(6n);
	const front = new Front();
	front.serve(a.consume());
	const ranges = [
		{ start: 8n, end: 8n },
		{ start: 0n, end: 8n },
	];
	const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: Duration.millis(3_600_000) }, ranges }));
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	await settle();
	expect(drain(sub)).toEqual([6n]);
	hooks.skipTrackGroups(tb.producer, 0n, 6n);
	front.serve(b.consume());
	await settle();
	expect(drain(sub)).toEqual([]);
	hooks.skipTrackGroups(tb.producer, 7n, 8n);
	tb.write(8n);
	tb.write(9n);
	await settle();
	expect(drain(sub)).toEqual([8n]);
	expect(await isPending(sub.recvGroup())).toBe(false);
	expect(await sub.recvGroup()).toBeUndefined();
});

test("a read with dispositions waits for another route after a buffered failure", async () => {
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	const pending = ta.producer.requests();
	const front = new Front();
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	defer(() => {
		pending.close();
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	hooks.abortGroup(ta.write(0n, 1, false), new StreamError(StreamCode.SessionClosed));
	expect(hooks.tryRecvGroup(sub, true).kind).toBe("idle");
	tb.write(0n, 3);
	front.serve(b.consume());
	await settle();
	const recv = hooks.tryRecvGroup(sub, true);
	if (recv.kind !== "group") throw new Error(`expected group 0, got ${recv.kind}`);
	const group = recv.group;
	expect(group.start).toBe(0n);
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.1");
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.2");
	expect(await group.readFrame()).toBeUndefined();
});

test("a fork continues its open group across a route failure after its parent closes", async () => {
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	// A refetch from route a, should the failure land before b serves, waits on a's request
	// handler rather than failing at once.
	const pending = ta.producer.requests();
	const front = new Front();
	front.serve(a.consume());
	const parent = front.consumer.track("seq").subscribe();
	const fork = parent.fork();
	defer(() => {
		pending.close();
		parent.close();
		fork.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	const stalled = ta.write(0n, 1, false);
	const group = await fork.recvGroup();
	if (!group) throw new Error("expected group 0");
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
	parent.close();

	const next = group.readFrame();
	tb.write(0n, 3);
	front.serve(b.consume());
	hooks.abortGroup(stalled, new StreamError(StreamCode.SessionClosed));
	expect(dec.decode((await next)?.payload)).toBe("0.1");
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.2");
	expect(await group.readFrame()).toBeUndefined();
});

test.each(["conclude", "park"] as const)("a fork made after the front's %s replays its parent's copy", async (end) => {
	const a = new BroadcastProducer();
	const ta = copy(a);
	const front = new Front();
	front.serve(a.consume());
	const parent = front.consumer.track("seq").subscribe();
	ta.write(0n);
	ta.write(1n);
	expect(drain(parent)).toEqual([1n, 0n]);
	front[end]();
	const fork = parent.fork(withMax({ delay: { max: Duration.millis(10_000) } }));
	defer(() => {
		parent.close();
		fork.close();
		front.consumer.close();
		a.close();
	});
	expect(drain(fork)).toEqual([1n, 0n]);
});

test("a resumed fork has its own preferences and replay cursor", async () => {
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	const front = new Front();
	front.serve(a.consume());
	const parent = front.consumer.track("seq").subscribe(everyRange({ ranges: [{ start: 1n }] }, { priority: 2 }));
	ta.write(0n);
	ta.write(1n);
	expect(drain(parent)).toEqual([1n]);
	const fork = parent.fork(withMax({ priority: 7, delay: { max: Duration.millis(10_000) } }));
	defer(() => {
		parent.close();
		fork.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	expect(drain(fork)).toEqual([1n, 0n]);
	fork.update(everyRange({}, { priority: 9 }));
	expect(topPolicy(parent.subscription.peek())?.priority).toBe(2);
	expect(topPolicy(fork.subscription.peek())?.priority).toBe(9);
	const subscribed = tb.producer.subscription.changed();
	front.serve(b.consume());
	expect(topPolicy(await subscribed)?.priority).toBe(9);
	const narrowed = tb.producer.subscription.changed();
	fork.close();
	expect(topPolicy(await narrowed)?.priority).toBe(2);
	tb.write(2n);
	expect(drain(parent)).toEqual([2n]);
	parent.close();
	await unwanted(tb.producer.demand());
});

test("a resumed fork shares an on-demand track request", async () => {
	const a = new BroadcastProducer();
	const requested = wireOf(a).requested();
	const front = new Front();
	front.serve(a.consume());
	const parent = front.consumer.track("seq").subscribe();
	const request = await requested;
	if (!request) throw new Error("expected on-demand track request");
	const producer = request.accept();
	const extra = wireOf(a).requested();
	const fork = parent.fork();
	try {
		producer.writeFrame({ payload: enc.encode("shared"), timestamp: Timestamp.unscaled(0n) });
		for (const subscriber of [parent, fork]) {
			const group = await subscriber.recvGroup();
			expect(dec.decode((await group?.readFrame())?.payload)).toBe("shared");
			group?.close();
		}
	} finally {
		parent.close();
		fork.close();
		front.consumer.close();
		a.close();
	}
	expect(await extra).toBeUndefined();
});

test("a finished routed track reads on when a drained time range widens", async () => {
	manual();
	const origin = new Producer();
	defer(() => origin.close());
	const route = origin.route(path, { identity: { id: IDENTITY, epoch: 0n } });
	const source = defined(
		route.broadcast.createTrack("catalog", { timescale: Timescale.MILLI, maxAge: DEFAULT_EXPIRY }),
	);
	for (const at of [0, 4000]) {
		source.appendGroup({ payload: new Uint8Array([1]), timestamp: Timestamp.fromMillis(at) }).finish();
	}
	source.finish();

	const follow = origin.follow(path);
	defer(() => follow.close());
	const window = (end: bigint) => ({ ranges: [{ start: 2000n, end, order: "ascending" as const, priority: 0 }] });
	const sub = defined(follow.active.peek()).track("catalog").subscribe(window(3000n));
	defer(() => sub.close());
	const ordered = sub.ordered();
	expect((await ordered.nextGroup())?.start).toBe(0n);
	expect(await ordered.nextGroup()).toBeUndefined();
	expect(sub.closed.peek()).toBeUndefined();
	sub.update(window(4060n));
	expect((await ordered.nextGroup())?.start).toBe(4000n);
	expect(await ordered.nextGroup()).toBeUndefined();
});

test("narrowing a route cap does not reopen a drained copy", async () => {
	const { clock } = manual();
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	hooks.receiveTrack(ta.producer);
	hooks.receiveTrack(tb.producer);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe({ ranges: [{ start: 0n, end: 1n }] });
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	ta.write(0n);
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([0n]);
	// Give the old copy a wider cap before the replacement proves its first group.
	ta.write(4n);
	ta.producer.finish();
	front.serve(b.consume());
	await clock.advance(Duration.ZERO);
	tb.write(0n);
	tb.producer.finish();
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([]);
	expect(sub.closed.peek()).toBeUndefined();
	front.conclude();
	expect(await sub.finished()).toMatchObject({ group: 5n, frame: 0 });
});

// A bounded window that drained short of a finished track's end has not ended the read: it stays
// open through a failover, and a widened window reads the rest from the new route.
test("a window drained short of a finished track's end survives a failover", async () => {
	manual();
	const fx = await setup();
	defer(fx.close);
	const finished = (source: BroadcastProducer) => {
		const track = defined(source.createTrack("catalog", { timescale: Timescale.MILLI, maxAge: DEFAULT_EXPIRY }));
		for (const at of [0, 4000]) {
			track.appendGroup({ payload: new Uint8Array([1]), timestamp: Timestamp.fromMillis(at) }).finish();
		}
		track.finish();
	};
	finished(fx.a);
	finished(fx.b);
	const window = (end: bigint) => ({ ranges: [{ start: 2000n, end, order: "ascending" as const, priority: 0 }] });
	const sub = fx.active.track("catalog").subscribe(window(3000n));
	defer(() => sub.close());
	const ordered = sub.ordered();
	expect((await ordered.nextGroup())?.start).toBe(0n);
	expect(await ordered.nextGroup()).toBeUndefined();
	expect(sub.closed.peek()).toBeUndefined();
	await fx.swap();
	fx.disposeA();
	await settle();
	expect(sub.closed.peek()).toBeUndefined();
	sub.update(window(4060n));
	expect((await ordered.nextGroup())?.start).toBe(4000n);
	expect(await ordered.nextGroup()).toBeUndefined();
});

// A window through a finished track's end but above its first group still owes what a lowered
// start asks for, so draining it leaves the read open.
test("a window drained from above a finished track's start reads a lowered start", async () => {
	const { clock } = manual();
	const front = new Front();
	const a = new BroadcastProducer();
	const ta = copy(a);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe({ ranges: [{ start: 1n, end: 2n, order: "ascending" }] });
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
	});
	for (const key of [0n, 1n, 2n]) ta.write(key);
	ta.producer.finish();
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([1n, 2n]);
	await clock.advance(Duration.ZERO);
	expect(sub.closed.peek()).toBeUndefined();
	sub.update({ ranges: [{ start: 0n, end: 2n, order: "ascending" }] });
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([0n]);
	expect(await sub.finished()).toMatchObject({ group: 3n, frame: 0 });
});

// The control for the two above: a window over the whole finished track ends the read once drained.
test("a window over a whole finished track ends once drained", async () => {
	const { clock } = manual();
	const front = new Front();
	const a = new BroadcastProducer();
	const ta = copy(a);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe({ ranges: [{ start: 0n, end: 2n, order: "ascending" }] });
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
	});
	for (const key of [0n, 1n, 2n]) ta.write(key);
	ta.producer.finish();
	await clock.advance(Duration.ZERO);
	expect(drain(sub)).toEqual([0n, 1n, 2n]);
	expect(await sub.finished()).toMatchObject({ group: 3n, frame: 0 });
});

test("a subscription reads on across a same-identity route swap, each group once", async () => {
	const { a, b, active, request, swap, close } = await setup();
	const ta = copy(a);
	const tb = copy(b);
	const sub = active.track("seq").subscribe(withMax({ delay: { max: Duration.millis(10_000) } }));
	ta.write(0n);
	expect(drain(sub)).toEqual([0n]);

	// Both routes deliver group 1; the reader takes it once.
	ta.write(1n);
	tb.write(0n);
	tb.write(1n);
	await swap();
	expect(request.active.peek()).toBe(active);
	tb.write(2n);
	expect(drain(sub)).toEqual([2n, 1n]);

	// The replaced route's later groups are the new route's to deliver.
	ta.write(3n);
	expect(drain(sub)).toEqual([]);
	tb.write(3n);
	expect(drain(sub)).toEqual([3n]);

	sub.close();
	close();
});

// A watch no longer looking, or one that never judges, leaves a short close to the reader.
for (const watch of ["race", "givenUp"] as const) {
	test(`a short group a ${watch} watched continues from the replacement`, async () => {
		const { a, b, swap, active, close } = await setup();
		const ta = copy(a);
		const tb = copy(b);
		const sub = active.track("seq").subscribe(withMax({ delay: { max: Duration.millis(300_000) } }));
		const short = ta.write(0n, 1, false);
		const group = sub.tryRecvGroup();
		if (!group) throw new Error("expected group 0");
		expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
		// A race decided by its other side drops its watch; a publisher's give-up watch stays.
		const given = watch === "givenUp" ? new GivenUp(group) : undefined;
		if (watch === "race") expect(await race([Promise.resolve("ready"), group.closed])).toBe("ready");
		const whole = tb.write(0n, 3, false);
		short.finish();
		await settle();
		await swap();
		expect(dec.decode((await group.readFrame())?.payload)).toBe("0.1");
		expect(dec.decode((await group.readFrame())?.payload)).toBe("0.2");
		whole.finishAt(3n);
		expect(await group.readFrame()).toBeUndefined();
		expect(given?.peek()).toBeUndefined();
		given?.close();

		sub.close();
		close();
	});
}

test("a short group the replacement lacks reads on once it lands there", async () => {
	const { a, b, swap, active, close } = await setup();
	const ta = copy(a);
	const tb = copy(b);
	const sub = active.track("seq").subscribe(withMax({ delay: { max: Duration.millis(300_000) } }));
	ta.write(0n, 1);
	const group = sub.tryRecvGroup();
	if (!group) throw new Error("expected group 0");
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
	await swap();
	const reading = group.readFrame();
	await settle();
	tb.write(0n, 2);
	expect(dec.decode((await reading)?.payload)).toBe("0.1");
	expect(await group.readFrame()).toBeUndefined();

	sub.close();
	close();
});

/**
 * As above, with the replacement a front of its own: a refused fetch of the rest is no verdict while
 * the group may still land there, which reads it on once it does, or ends it where that copy closed
 * it. Mirrors the Rust `a_short_group_a_nested_replacement_lacks_reads_on_once_it_lands`.
 */
for (const whole of [true, false]) {
	test(`a short group a nested replacement lacks reads on once it lands there (whole: ${whole})`, async () => {
		const { origin, a, b, active, close } = await setup();
		const ta = copy(a);
		const tb = copy(b);
		const inner = new Front();
		inner.serve(b.consume());
		const sub = active.track("seq").subscribe(withMax({ delay: { max: Duration.millis(300_000) } }));
		ta.write(0n, 1);
		const group = sub.tryRecvGroup();
		if (!group) throw new Error("expected group 0");
		expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
		const handle = wireOf(origin).receive(path, WireRoute.normalize({ identity: IDENTITY, cost: 1n }));
		void (async () => {
			for await (const request of handle.requested()) request.serve(inner.consumer);
		})();
		await settle();
		await settle();
		const reading = group.readFrame();
		await settle();
		expect(await isPending(reading)).toBe(true);
		tb.write(0n, whole ? 2 : 1);
		if (whole) expect(dec.decode((await reading)?.payload)).toBe("0.1");
		else expect(await reading).toBeUndefined();
		expect(await group.readFrame()).toBeUndefined();

		sub.close();
		handle.close();
		inner.consumer.close();
		close();
	});
}

/** A route serving `source` whose track info answers only once `gate` resolves, through every handle the front clones. */
function gated(source: BroadcastProducer, gate: Promise<void> | track.Info): BroadcastConsumer {
	class Gated extends BroadcastConsumer {
		constructor(shared?: never) {
			super(shared);
			const original = wireOf(this).resolveTrackInfo;
			overrideBroadcastWire(this, {
				resolveTrackInfo: async (name, signal) => {
					if (!(gate instanceof Promise)) return gate;
					await gate;
					return original(name, signal);
				},
			});
		}

		override clone(): Gated {
			return new Gated(this.shareState());
		}

		static of(consumer: BroadcastConsumer): Gated {
			return new Gated((consumer as Gated).shareState());
		}
	}
	return Gated.of(source.consume());
}

// The front splices a copy in once its info answers; a short close the serving copy makes
// meanwhile waits for that answer. Mirrors `a_short_group_waits_for_a_staged_replacement`.
for (const spliced of [true, false]) {
	test(`a short group waits for the copy the front is splicing in (spliced: ${spliced})`, async () => {
		const { clock } = manual();
		const front = new Front();
		const sources = [new BroadcastProducer(), new BroadcastProducer()];
		let answer = () => {};
		const handles = [sources[0].consume(), gated(sources[1], new Promise((resolve) => (answer = resolve)))];
		const short = copy(sources[0]).write(0n, 1, false);
		// A copy claiming other metadata is refused, so the close stands.
		const next = spliced ? copy(sources[1]) : { producer: defined(sources[1].createTrack("seq", INFO_REFUSED)) };
		front.serve(handles[0]);
		const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
		defer(() => {
			sub.close();
			front.consumer.close();
			for (const handle of handles) handle.close();
			for (const source of sources) source.close();
		});
		await clock.advance(Duration.ZERO);
		const group = sub.tryRecvGroup();
		if (!group) throw new Error("expected group 0");
		expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
		front.serve(handles[1]);
		short.finish();
		// A read waits for the splice; so does `closed` awaited without one, which a refusal settles.
		const reading = spliced ? group.readFrame().then((frame) => frame && dec.decode(frame.payload)) : group.closed;
		expect(await isPending(Promise.resolve(reading))).toBe(true);
		if ("write" in next) next.write(0n, 2);
		answer();
		expect(await reading).toBe(spliced ? "0.1" : null);
		if (spliced) expect(await group.readFrame()).toBeUndefined();
	});
}

// A copy whose end settled aborts cleanly for its readers. Its session ending still says its
// route failed, so a group it closed short reads on from the route replacing it; a subscription
// reset alone leaves the route serving, so the close stands. Mirrors
// `a_short_group_waits_for_a_replacement_after_its_settled_copy_fails`.
for (const lost of [true, false]) {
	test(`a short group after its settled copy aborts (session ended: ${lost})`, async () => {
		const { clock } = manual();
		const front = new Front();
		const sources = [new BroadcastProducer(), new BroadcastProducer()];
		const handles = sources.map((source) => source.consume());
		const route = copy(sources[0]);
		const short = route.write(0n, 1, false);
		route.producer.finish();
		front.serve(handles[0]);
		const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
		defer(() => {
			sub.close();
			front.consumer.close();
			for (const handle of handles) handle.close();
			for (const source of sources) source.close();
		});
		await clock.advance(Duration.ZERO);
		const group = sub.tryRecvGroup();
		if (!group) throw new Error("expected group 0");
		expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
		short.finish();
		hooks.abortTrack(route.producer, new StreamError(lost ? StreamCode.SessionClosed : StreamCode.Cancel));
		const reading = group.readFrame().then((frame) => frame && dec.decode(frame.payload));
		if (lost) {
			expect(await isPending(reading)).toBe(true);
			copy(sources[1]).write(0n, 2);
			front.serve(handles[1]);
			expect(await reading).toBe("0.1");
		}
		expect(await (lost ? group.readFrame() : reading)).toBeUndefined();
	});
}

// A close below only frames a filtered read discarded ends it cleanly, as an empty range does.
// Mirrors the Rust test.
test("a short close below skipped frames ends the read", async () => {
	const { a, b, swap, active, close } = await setup();
	const ta = copy(a);
	const tb = copy(b);
	const sub = active.track("seq").subscribe(withMax({ delay: { max: Duration.millis(300_000) } }));
	const first = ta.write(0n, 2, false);
	const group = sub.tryRecvGroup();
	if (!group) throw new Error("expected group 0");
	const reading = group.readFrameIndex({ from: 2 }).then(
		(frame) => frame,
		(e: unknown) => e,
	);
	expect(await isPending(reading)).toBe(true);
	const second = tb.write(0n, 1, false);
	await swap();
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
	await settle();
	second.finish();
	await settle();
	expect(await reading).toBeUndefined();
	expect(first).toBeDefined();

	sub.close();
	close();
});

// Fails with the verdict of the route that took over, as Rust does. Mirrors the Rust test.
test("a short close below the frames read fails with the next route's verdict", async () => {
	const { origin, a, b, swap, active, close } = await setup();
	const ta = copy(a);
	const tb = copy(b);
	const sub = active.track("seq").subscribe(withMax({ delay: { max: Duration.millis(300_000) } }));
	const first = ta.write(0n, 2, false);
	const group = sub.tryRecvGroup();
	if (!group) throw new Error("expected group 0");
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.1");
	// The read moves onto b at frame 2 once a fails, and waits there.
	const second = tb.write(0n, 1, false);
	const disposeB = await swap();
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
	await settle();
	const reading = group.readFrame().then(
		(frame) => frame,
		(e: unknown) => e,
	);
	expect(await isPending(reading)).toBe(true);
	// c takes over before it holds the group, then b closes the group below that frame, and c
	// gives it up.
	const c = new BroadcastProducer();
	const tc = copy(c);
	const disposeC = serve(origin, c, 0n);
	await settle();
	await settle();
	expect(await isPending(reading)).toBe(true);
	second.finish();
	await settle();
	expect(await isPending(reading)).toBe(true);
	hooks.dropTrackGroups(tc.producer, 0n, 1n, { reason: "drop" });
	await settle();
	const err = await reading;
	expect(toStreamCode(err)).toBe(StreamCode.NotFound);
	expect(toStreamCode(await group.closed)).toBe(StreamCode.NotFound);
	expect(first).toBeDefined();

	sub.close();
	disposeC();
	disposeB();
	close();
});

const HOUR = Duration.millis(3_600_000);

/**
 * A reader of group 0 past its first frame on route `a`, which closed the group there without
 * declaring its end, as a bare FIN does, unless `closes` is false and it stalls open. Mirrors the
 * Rust `Handover`.
 */
async function handover({
	budget = HOUR,
	closes = true,
	compression = INFO.compression,
}: {
	budget?: Duration;
	closes?: boolean;
	compression?: track.Info["compression"];
} = {}) {
	const { clock } = manual();
	const front = new Front();
	const info = { ...INFO, timescale: Timescale.MILLI, compression };
	const sources: BroadcastProducer[] = [];
	const next = () => {
		const source = new BroadcastProducer();
		sources.push(source);
		return { source, ...timedCopyOf(defined(source.createTrack("seq", info))) };
	};
	const a = next();
	front.serve(a.source.consume());
	const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: budget } }));
	defer(() => {
		sub.close();
		front.consumer.close();
		for (const source of sources) source.close();
	});
	await clock.advance(Duration.ZERO);
	const first = a.write(0n, 1, false);
	await settle();
	const group = sub.tryRecvGroup();
	if (!group) throw new Error("expected group 0");
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
	if (closes) first.finish();
	const read = () => group.readFrame().then((frame) => frame && dec.decode(frame.payload));
	return {
		front,
		group,
		next,
		read,
		/** Serve a copy holding the first `frames` frames of group 0, still open. */
		async adopt(frames: number) {
			const copy = next();
			const held = copy.write(0n, frames, false);
			front.serve(copy.source.consume());
			await settle();
			return { ...copy, held };
		},
		/** The parked read ended the group cleanly, as every later look at it agrees. */
		async ends(reading: Promise<string | undefined>) {
			expect(await reading).toBeUndefined();
			expect(await read()).toBeUndefined();
			expect(await group.nextFrame()).toBeUndefined();
			expect(await group.closed).toBeNull();
			expect(group.closed.peek()).toBeNull();
			expect(await hooks.groupDone(group)).toBeNull();
			expect(hooks.groupFailed(group)).toBeUndefined();
			expect(group.done).toBe(true);
			expect(group.tryReadFrame()).toBeUndefined();
			expect(group.frameCount).toBe(1);
			await group.readable();
			expect(group.staleUnder).toBeUndefined();
		},
		/** The parked read failed the group with `code`, as every later look at it agrees. */
		async fails(reading: Promise<string | undefined>, code: StreamCode) {
			for (const outcome of [() => reading, read]) {
				const err = await outcome().then(
					(frame) => frame,
					(err: unknown) => err,
				);
				expect(toStreamCode(err)).toBe(code);
			}
			expect(toStreamCode(await group.closed)).toBe(code);
		},
	};
}

const old = () => new StreamError(StreamCode.Old);

// A group a route closed cleanly, without declaring its end, ends there once the copy adopted to
// look for more is reset showing none. Mirrors the Rust
// `a_clean_close_stands_once_the_replacement_is_reset`.
for (const parked of ["read", "closed", "nothing"] as const) {
	test(`a clean close stands once the copy adopted past it is reset (parked: ${parked})`, async () => {
		const { group, read, adopt, ends } = await handover();
		const { held } = await adopt(1);
		const reading = read();
		expect(await isPending(reading)).toBe(true);
		const closed = parked === "closed" ? group.closed.then((value) => value) : undefined;
		if (parked === "nothing") {
			// Only a caller peeking at the handle looks.
			expect(group.closed.peek()).toBeUndefined();
			expect(hooks.groupFailed(group)).toBeUndefined();
		}
		hooks.abortGroup(held, old());
		if (closed !== undefined) expect(await closed).toBeNull();
		if (parked === "nothing") expect(group.closed.peek()).toBeNull();
		await ends(reading);
	});
}

// Mirrors the Rust `a_clean_close_stands_once_the_replacement_closes_below_it`.
test("a clean close stands once the copy adopted past it closes below it", async () => {
	const { read, adopt, ends } = await handover();
	const { held } = await adopt(0);
	const reading = read();
	expect(await isPending(reading)).toBe(true);
	held.finish();
	await ends(reading);
});

// Mirrors the Rust `a_clean_close_stands_once_the_replacement_goes_stale`.
for (const served of [false, true]) {
	test(`a clean close stands once the copy adopted past it goes stale (served: ${served})`, async () => {
		const { group, read, adopt, ends } = await handover({ budget: Duration.secs(1) });
		// A publisher serving the group watches its budget too, and leaves it to the read still out.
		const given = served ? new GivenUp(group) : undefined;
		const { write } = await adopt(1);
		const reading = read();
		expect(await isPending(reading)).toBe(true);
		for (const key of [1n, 3n]) write(key);
		expect(await reading).toBeUndefined();
		expect(given?.peek()).toBeUndefined();
		given?.close();
		await ends(reading);
	});
}

// While the publisher writes instead, nothing reads the group to its end, and its bytes are stale.
test("a group a clean close ended still expires while it is written", async () => {
	const { group, read, adopt } = await handover({ budget: Duration.secs(1) });
	const { write } = await adopt(1);
	void read().catch(() => {});
	await settle();
	for (const key of [1n, 3n]) write(key);
	await settle();
	const given = new GivenUp(group);
	expect(toStreamCode(await given.write(() => new Promise(() => {})))).toBe(StreamCode.Old);
	given.close();
});

// A copy that shows a frame at or past the close, delivered or not, whole or still arriving, proves
// the close cut the group short, so its failure or expiry is the group's. A reader takes a plain
// frame as it arrives, but not a compressed one. Mirrors the Rust
// `a_replacement_showing_more_overrules_a_clean_close`.
for (const more of ["delivered", "unread", "arriving", "inflating"] as const) {
	for (const expires of [false, true]) {
		// A frame in hand is drained first, so only a reset loses one unread.
		if (more === "unread" && expires) continue;
		test(`a replacement showing more overrules a clean close (more: ${more}, expires: ${expires})`, async () => {
			const compression = more === "inflating" ? "deflate" : "none";
			const { read, adopt, fails } = await handover({ budget: Duration.secs(1), compression });
			const { held, write } = await adopt(1);
			let reading = read();
			expect(await isPending(reading)).toBe(true);
			if (more === "arriving" || more === "inflating") {
				held.createFrame({ size: 4, timestamp: Timestamp.fromMillis(0) }).write(enc.encode("0."));
				await settle();
			} else {
				held.writeFrame({ payload: enc.encode("0.1"), timestamp: Timestamp.fromMillis(0) });
				expect(await reading).toBe("0.1");
				if (more === "unread") {
					held.createFrame({ size: 4, timestamp: Timestamp.fromMillis(0) });
				}
				reading = read();
				expect(await isPending(reading)).toBe(true);
			}
			if (expires) for (const key of [1n, 3n]) write(key);
			else hooks.abortGroup(held, old());
			await fails(reading, StreamCode.Old);
		});
	}
}

// A serving copy that starts past the close shows the group runs on, though the reader cannot
// continue there: the group fails instead of passing off what it read as whole. Mirrors the Rust
// `a_replacement_starting_past_a_clean_close_fails_the_group`.
for (const shed of [false, true]) {
	test(`a replacement starting past a clean close fails the group (reset: ${shed})`, async () => {
		const { front, next, read, fails } = await handover();
		const { source, producer } = next();
		const requests = producer.requests();
		const held = hooks.receiveGroup(producer, { start: 0n, offset: 3 });
		held.writeFrame({ payload: enc.encode("0.3"), timestamp: Timestamp.fromMillis(0) });
		front.serve(source.consume());
		const reading = read();
		expect(await isPending(reading)).toBe(true);
		const fill = await requests.requestedFill();
		expect(fill?.start).toBe(0n);
		if (shed) hooks.abortGroup(held, old());
		await settle();
		fill?.refuseGroups(0n, 1n, new StreamError(StreamCode.NotFound));
		await fails(reading, shed ? StreamCode.Old : StreamCode.NotFound);
	});
}

// Mirrors the Rust `a_stalled_group_fails_with_its_replacement`.
test("a stalled group fails with its replacement", async () => {
	const { read, adopt, fails } = await handover({ closes: false });
	const { held } = await adopt(1);
	const reading = read();
	expect(await isPending(reading)).toBe(true);
	hooks.abortGroup(held, old());
	await fails(reading, StreamCode.Old);
});

// A close stands across every copy adopted since that shows nothing past it, and gives way to one
// that does, whose end is then the group's. Mirrors the Rust
// `a_clean_close_stands_across_a_chain_of_replacements`.
for (const chain of ["nothing", "more", "arrived"] as const) {
	test(`a clean close stands across a chain of replacements (shown: ${chain})`, async () => {
		const { group, read, adopt, ends, fails } = await handover({ compression: "deflate" });
		const b = await adopt(1);
		const reading = read();
		expect(await isPending(reading)).toBe(true);
		// What a copy showed outlives it.
		if (chain === "arrived") b.held.createFrame({ size: 4, timestamp: Timestamp.fromMillis(0) });
		const c = await adopt(1);
		expect(await isPending(reading)).toBe(true);
		if (chain === "more") {
			c.held.writeFrame({ payload: enc.encode("0.1"), timestamp: Timestamp.fromMillis(0) });
			c.held.finishAt(1n);
			expect(await reading).toBe("0.1");
			expect(await read()).toBeUndefined();
			expect(group.end).toBe(1n);
			return;
		}
		hooks.abortGroup(c.held, old());
		if (chain === "arrived") await fails(reading, StreamCode.Old);
		else await ends(reading);
	});
}

// Falling back to the copy that closed the group, once the one adopted past it fails with its route,
// ends the group there only if that one showed no more of it.
for (const arrived of [false, true]) {
	test(`a read back on the copy that closed the group short (arrived past it: ${arrived})`, async () => {
		const { read, adopt, ends, fails } = await handover({ compression: "deflate" });
		const { held, producer } = await adopt(1);
		const reading = read();
		expect(await isPending(reading)).toBe(true);
		if (arrived) held.createFrame({ size: 4, timestamp: Timestamp.fromMillis(0) });
		const lost = new StreamError(StreamCode.SessionClosed);
		hooks.abortGroup(held, lost);
		hooks.abortTrack(producer, lost);
		if (arrived) await fails(reading, StreamCode.NotFound);
		else await ends(reading);
	});
}

test("a short group ends as it closed while its copy still serves", async () => {
	const { a, active, close } = await setup();
	const ta = copy(a);
	const sub = active.track("seq").subscribe(withMax({ delay: { max: Duration.millis(300_000) } }));
	ta.write(0n, 1);
	const group = sub.tryRecvGroup();
	if (!group) throw new Error("expected group 0");
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
	expect(group.done).toBe(true);
	expect(await group.closed).toBeNull();
	expect(await group.readFrame()).toBeUndefined();

	sub.close();
	close();
});

test("a short group ends once no route is left to ask", async () => {
	const { a, active, request, disposeA, close } = await setup();
	const ta = copy(a);
	const sub = active.track("seq").subscribe(withMax({ delay: { max: Duration.millis(300_000) } }));
	ta.write(0n, 1);
	const group = sub.tryRecvGroup();
	if (!group) throw new Error("expected group 0");
	request.close();
	disposeA();
	await settle();
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
	expect(await group.readFrame()).toBeUndefined();

	sub.close();
	close();
});

test("a group no route continues is given up once a newer one supersedes it", async () => {
	const { a, b, swap, active, close } = await setup();
	const ta = copy(a);
	const tb = copy(b);
	const sub = active.track("seq").subscribe();
	const stalled = ta.write(0n, 1, false);
	const group = sub.tryRecvGroup();
	if (!group) throw new Error("expected group 0");
	await group.readFrame();

	// The new route never had group 0, and its group 1 is past a zero budget's reach for it.
	tb.write(1n);
	await swap();
	hooks.abortGroup(stalled, new StreamError(StreamCode.SessionClosed));
	await expect(group.readFrame()).rejects.toBeInstanceOf(StreamError);
	expect(drain(sub)).toEqual([1n]);

	sub.close();
	close();
});

// A stalled group is judged against every newer group, whatever the reader's window, whether the new route already
// holds it or is still being asked for it.
for (const [name, ready] of [
	["a recovered group expires against newer groups", true],
	["a pending recovery expires against newer groups", false],
] as const) {
	test.each([
		["outside the window", 0n, undefined, 4n],
		// The old route's group 4 puts the boundary past the window: the new route's
		// subscription asks for nothing, but groups 1 to 3 still belong to the reader.
		["below the boundary", 3n, 4n, 3n],
	] as const)(`${name} (%s)`, async (_name, end, held, newer) => {
		const { a, b, swap, active, close } = await setup();
		const ta = timedCopy(a);
		const tb = timedCopy(b);
		const sub = active
			.track("seq")
			.subscribe(withMax({ delay: { max: Duration.millis(2_000) }, ranges: [{ end }] }));
		ta.write(0n, 1, false);
		const group = defined(sub.tryRecvGroup());
		expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
		if (held !== undefined) ta.write(held);

		if (ready) tb.write(0n, 1, false);
		await swap();
		const next = group.readFrame();
		next.catch(() => {});
		expect(await isPending(next)).toBe(true);
		for (let key = 1n; key <= newer; key++) tb.write(key);
		await expectOld(next);

		group.close();
		sub.close();
		close();
	});
}

// An unbounded reader judges a group moved onto a replaced copy past that copy's cap: the copy's
// newer groups, held for others, expire it.
test("a group moved onto a capped copy expires within an unbounded reader's window", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	ta.write(0n, 1, false);
	const group = await sub.recvGroup();
	if (group?.start !== 0n) throw new Error("expected group 0");
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");

	// The switch caps A at group 0. The stalled read moves onto B, which then fails it, so it
	// continues from A, the replaced copy still holding it.
	front.serve(b.consume());
	await settle();
	const failing = tb.write(0n, 1, false);
	const next = group.readFrame();
	next.catch(() => {});
	await settle();
	hooks.abortGroup(failing, new StreamError(StreamCode.SessionClosed));
	expect(await isPending(next)).toBe(true);

	for (let key = 1n; key <= 4n; key++) ta.write(key);
	await expectOld(next);

	group.close();
	sub.close();
	front.consumer.close();
	a.close();
	b.close();
});

// A replaced copy that fails while it still owes a group hands it to the serving route, and each read
// settles. Mirrors the Rust `a_failed_replaced_copy_backfills_once`.
test("a failed replaced copy backfills once", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: null } }));
	ta.write(0n);
	expect(drain(sub)).toEqual([0n]);
	// Held under the cap, so the switch leaves both to the replaced copy.
	const open = ta.write(1n, 1, false);
	ta.write(2n);
	front.serve(b.consume());
	await settle();
	tb.write(1n);
	// The old route fails before group 1 went out: the serving route owes it.
	hooks.abortGroup(open, new StreamError(StreamCode.SessionClosed));
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
	const got: bigint[] = [];
	for (let i = 0; i < 2; i++) {
		const next = sub.recvGroup();
		next.catch(() => {});
		await settle();
		expect(await isPending(next)).toBe(false);
		const group = await next;
		if (group) got.push(group.start);
	}
	expect(got.sort((x, y) => (x < y ? -1 : x > y ? 1 : 0))).toEqual([1n, 2n]);

	sub.close();
	front.consumer.close();
	a.close();
	b.close();
});

// A group moved onto another copy wakes when the reader's cursor cap rises over groups that expire
// it. Mirrors the Rust `a_recovered_group_wakes_when_the_readers_cap_rises`.
test("a recovered group wakes when the reader's cap rises", async () => {
	const { a, b, swap, active, close } = await setup();
	const ta = copy(a);
	const tb = copy(b);
	const sub = active
		.track("seq")
		.subscribe()
		.withRange({ end: { excluded: 1n } });
	ta.write(0n, 1, false);
	const group = sub.tryRecvGroup();
	if (!group) throw new Error("expected group 0");
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");

	tb.write(0n, 1, false);
	await swap();
	const next = group.readFrame();
	next.catch(() => {});
	for (let key = 1n; key <= 4n; key++) tb.write(key);
	expect(await isPending(next)).toBe(true);

	sub.withRange({ end: { excluded: 5n } });
	await expectOld(next);

	group.close();
	sub.close();
	close();
});

// Moq-transport provenance is content, like Rust's `properties`: a copy over another draft differs.
for (const [name, before, after] of [
	["track properties", { priority: 1 }, { priority: 2 }],
	["moq-transport provenance", { ietf: IetfVersion.DRAFT_22 }, {}],
] as const) {
	test(`a replacement claiming different ${name} is refused once the old copy runs out`, async () => {
		const { a, b, swap, active, close } = await setup();
		const old = defined(a.createTrack("seq", before));
		defined(b.createTrack("seq", after));
		const sub = active.track("seq").subscribe();
		expect(await sub.info()).toMatchObject(before);
		await swap();
		expect(sub.closed.peek()).toBeUndefined();

		// The old copy failing with its route is what ends the track.
		hooks.abortTrack(old, new StreamError(StreamCode.SessionClosed));
		await settle();
		expect(() => sub.tryRecvGroup()).toThrow("changed its properties");

		sub.close();
		close();
	});
}

// Mirrors `a_replacement_aborted_without_history_keeps_the_incumbent` in rs/moq-net/src/model/origin/tests.rs.
test("a replacement that answers and then aborts before its first group leaves the incumbent serving", async () => {
	const { a, b, swap, active, close } = await setup();
	const ta = copy(a);
	const tb = copy(b);
	const sub = active.track("seq").subscribe();
	ta.write(0n);
	expect(drain(sub)).toEqual([0n]);

	await swap();
	hooks.abortTrack(tb.producer, new StreamError(StreamCode.app(0)));
	await settle();
	expect(sub.closed.peek()).toBeUndefined();

	ta.write(1n);
	await settle();
	expect(drain(sub)).toEqual([1n]);

	// The incumbent's clean end is the track's, not the replacement's error.
	ta.producer.finish();
	expect(await sub.recvGroup()).toBeUndefined();

	sub.close();
	close();
});

// Mirrors the Rust front: an incumbent that finished cleanly ends the track whoever serves it.
test("a replacement that aborts before its first group after the incumbent finished ends the track cleanly", async () => {
	const { a, b, swap, active, close } = await setup();
	const ta = copy(a);
	const tb = copy(b);
	const sub = active.track("seq").subscribe();
	ta.write(0n);
	expect(drain(sub)).toEqual([0n]);

	await swap();
	ta.write(1n);
	ta.producer.finish();
	hooks.abortTrack(tb.producer, new StreamError(StreamCode.app(0)));
	await settle();
	const groups: bigint[] = [];
	for (let group = await sub.recvGroup(); group; group = await sub.recvGroup()) {
		groups.push(group.start);
		group.close();
	}
	expect(groups).toEqual([1n]);

	sub.close();
	close();
});

// Mirrors `readers_owed_nothing_below_the_incumbents_end_end_cleanly` in rs/moq-net/src/model/origin/tests.rs:
// a reader owed nothing below the incumbent's end, and one joining while the replacement has yet
// to deliver, end cleanly once the incumbent finished and the replacement aborted.
test("readers owed nothing below the incumbent's end end cleanly when the replacement aborts", async () => {
	const { a, b, swap, active, close } = await setup();
	const ta = copy(a);
	const tb = copy(b);
	const later = active.track("seq").subscribe({ ranges: [{ start: 3n }] });
	ta.write(0n);
	ta.write(1n);
	await swap();
	const joiner = active.track("seq").subscribe();
	await settle();
	ta.producer.finish();
	hooks.abortTrack(tb.producer, new StreamError(StreamCode.app(0)));
	await settle();

	// Time 3 falls in group 1, the incumbent's latest, so the later reader takes it as the Rust does.
	for (const reader of [later, joiner]) {
		const groups: bigint[] = [];
		for (let group = await reader.recvGroup(); group; group = await reader.recvGroup()) {
			groups.push(group.start);
			group.close();
		}
		expect(groups).toEqual([1n]);
	}

	later.close();
	joiner.close();
	close();
});

// A reader arriving after the replacement answered reads the incumbent too, as the Rust front
// serves it until the replacement delivers.
test("a reader joining before the replacement delivers keeps the incumbent when the replacement aborts", async () => {
	const { a, b, swap, active, close } = await setup();
	const ta = copy(a);
	const tb = copy(b);
	const first = active.track("seq").subscribe();
	ta.write(0n);
	expect(drain(first)).toEqual([0n]);
	await swap();
	const joiner = active.track("seq").subscribe();
	await settle();
	hooks.abortTrack(tb.producer, new StreamError(StreamCode.app(0)));
	await settle();
	ta.write(1n);
	await settle();
	expect(drain(joiner)).toContain(1n);
	expect(joiner.closed.peek()).toBeUndefined();

	first.close();
	joiner.close();
	close();
});

// Only an end some other copy settled cleanly excuses the serving copy's failure.
test("a serving copy that declares an end and then aborts short of it keeps the error", async () => {
	const { a, active, close } = await setup();
	const ta = copy(a);
	const sub = active.track("seq").subscribe();
	ta.write(0n, 1, false);
	ta.producer.finishAt({ group: 1n, frame: 0 });
	const group = await sub.recvGroup();
	group?.close();
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.app(0)));
	await settle();
	await expect(sub.recvGroup()).rejects.toThrow("64");

	sub.close();
	close();
});

// The Rust front judges the replacement by its copy, whatever each reader's window took from it:
// one that held a group delivered, so its later abort is the track's verdict for every reader.
test("a replacement that delivered is not undone by a reader whose window skipped its groups", async () => {
	const { a, b, swap, active, close } = await setup();
	const ta = copy(a);
	const tb = copy(b);
	const first = active.track("seq").subscribe();
	// Bounded by key: a time start would resolve to the group containing it, group 0 or 1 here.
	const later = active
		.track("seq")
		.subscribe()
		.withRange({ start: { included: 3n } });
	ta.write(0n);
	expect(drain(first)).toEqual([0n]);
	expect(drain(later)).toEqual([]);

	await swap();
	tb.write(1n);
	await settle();
	expect(drain(first)).toEqual([1n]);
	hooks.abortTrack(tb.producer, new StreamError(StreamCode.app(0)));
	await settle();
	expect(() => drain(later)).toThrow("64");
	ta.write(2n);
	await settle();
	expect(() => drain(first)).toThrow("64");

	first.close();
	later.close();
	close();
});

test("a replacement that aborts before its first group after the front concludes leaves the incumbent serving", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	ta.write(0n);
	expect(drain(sub)).toEqual([0n]);

	front.serve(b.consume());
	await settle();
	// No front is left to replace the replacement, but the incumbent still feeds the track.
	front.conclude();
	hooks.abortTrack(tb.producer, new StreamError(StreamCode.app(0)));
	await settle();
	expect(sub.closed.peek()).toBeUndefined();

	ta.write(1n);
	await settle();
	expect(drain(sub)).toEqual([1n]);
	ta.producer.finish();
	expect(await sub.recvGroup()).toBeUndefined();
	sub.close();
});

test("waiting for the end of a track whose replacement was refused ends with the refusal", async () => {
	const { a, b, swap, active, close } = await setup();
	const old = defined(a.createTrack("seq", { priority: 1 }));
	defined(b.createTrack("seq", { priority: 2 }));
	const sub = active.track("seq").subscribe();
	expect((await sub.info()).priority).toBe(1);
	await swap();
	const finished = sub.finished();
	finished.catch(() => {});

	// The old copy failing with its route leaves only the refusal.
	hooks.abortTrack(old, new StreamError(StreamCode.SessionClosed));
	await expect(finished).rejects.toThrow("changed its properties");

	sub.close();
	close();
});

test("a fetched group continued from an empty, already-closed copy releases that route once", async () => {
	const errors: unknown[] = [];
	const onError = (err: unknown) => errors.push(err);
	process.on("unhandledRejection", onError);
	try {
		const front = new Front();
		const a = new BroadcastProducer();
		const b = new BroadcastProducer();
		const c = new BroadcastProducer();
		copy(a);
		copy(b);
		copy(c);
		front.serve(a.consume());
		// A reader on another track holds each route's broadcast too.
		const sub = front.consumer.track("seq").subscribe();

		// Group 5 is empty: the first route fails it, the next holds it closed.
		const failing = hooks.createEmpty(defined(a.createTrack("fetch")), 5n);
		const group = await front.consumer.track("fetch").fetchGroup(5n);
		const read = group.readFrame();
		const whole = hooks.createEmpty(defined(b.createTrack("fetch")), 5n);
		whole.finish();
		front.serve(b.consume());
		await settle();
		hooks.abortGroup(failing, new StreamError(StreamCode.SessionClosed));
		expect(await read).toBeUndefined();
		group.close();
		await settle();

		// Moving off the route and closing everything gives back every hold, and no more.
		front.serve(c.consume());
		await settle();
		sub.close();
		front.consumer.close();
		await settle();
		a.close();
		b.close();
		c.close();
	} finally {
		process.off("unhandledRejection", onError);
	}
	expect(errors).toEqual([]);
});

test("a fetched group failing as it is handed out releases its route once", async () => {
	// The failure lands at each turn around the hand-out, so one lands between the fetch
	// returning and its recovery being attached.
	for (let turns = 0; turns < 24; turns++) {
		const front = new Front();
		const a = new BroadcastProducer();
		const b = new BroadcastProducer();
		const ta = copy(a);
		front.serve(a.consume());
		// A reader on another track of the same route holds the route's broadcast too.
		const sub = front.consumer.track("seq").subscribe();
		ta.write(0n);
		expect(drain(sub)).toEqual([0n]);

		const fa = defined(a.createTrack("fetch"));
		const failing = hooks.createEmpty(fa, 5n);
		failing.writeFrame({ payload: enc.encode("5.0"), timestamp: Timestamp.unscaled(failing.start) });
		const fetching = front.consumer.track("fetch").fetchGroup(5n);
		for (let turn = 0; turn < turns; turn++) await Promise.resolve();
		hooks.abortGroup(failing, new StreamError(StreamCode.SessionClosed));
		await settle();

		// The next route holds the fetched group whole; the old one still feeds the reader a
		// group the new route never has.
		const fb = defined(b.createTrack("fetch"));
		const whole = hooks.createEmpty(fb, 5n);
		whole.writeFrame({ payload: enc.encode("5.0"), timestamp: Timestamp.unscaled(whole.start) });
		whole.writeFrame({ payload: enc.encode("5.1"), timestamp: Timestamp.unscaled(whole.start) });
		whole.finish();
		defined(b.createTrack("seq"));
		front.serve(b.consume());
		const group = await fetching;
		const frames: string[] = [];
		for (let frame = await group.readFrame(); frame; frame = await group.readFrame())
			frames.push(dec.decode(frame.payload));
		expect(frames).toEqual(["5.0", "5.1"]);
		group.close();
		await settle();

		ta.write(1n);
		expect(drain(sub)).toEqual([1n]);

		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	}
});

test("a route that goes for good ends the track as its last copy does", async () => {
	const { a, active, disposeA, request, close } = await setup();
	const ta = copy(a);
	const sub = active.track("seq").subscribe();
	ta.write(0n);
	expect(drain(sub)).toEqual([0n]);

	hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
	disposeA();
	await settle();
	expect(request.active.peek()).toBeUndefined();
	await expect(sub.recvGroup()).rejects.toBeInstanceOf(StreamError);

	close();
});

// A relay refuses a subscription it cannot serve with a bare Internal, which is also how a
// route fails to deliver. While that route still serves, no move will replace the copy, so
// the read has to end with the refusal rather than wait for one.
test("a route that refuses the track while still serving ends the read with its cause", async () => {
	const { a, active, close } = await setup();
	const ta = copy(a);
	const sub = active.track("seq").subscribe();
	const read = sub.recvGroup().catch((e: unknown) => e);
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.Internal));
	expect(await isPending(read)).toBe(false);
	const err = await read;
	expect(err).toBeInstanceOf(StreamError);
	expect((err as StreamError).code).toBe(StreamCode.Internal);

	close();
});

test("a copy that fails mid-serve on a route still serving is subscribed afresh", async () => {
	const { a, active, close } = await setup();
	const ta = copy(a);
	const sub = active.track("seq").subscribe();
	ta.write(0n);
	expect(drain(sub)).toEqual([0n]);

	hooks.abortTrack(ta.producer, new StreamError(StreamCode.Internal));
	const again = copy(a);
	again.write(1n);
	const group = await sub.recvGroup();
	expect(group?.start).toBe(1n);

	sub.close();
	close();
});

// Mirrors `an_unroutable_route_strands_the_track_until_the_table_moves` in rs/moq-net/src/model/front/tests.rs.
for (const delivered of [true, false]) {
	test(`a copy that loses its route ${delivered ? "mid-serve" : "before delivering"} waits for the next route`, async () => {
		const { a, b, active, swap, close } = await setup();
		const ta = copy(a);
		const sub = active.track("seq").subscribe();
		if (delivered) {
			ta.write(0n);
			expect(drain(sub)).toEqual([0n]);
		}

		hooks.abortTrack(ta.producer, new StreamError(StreamCode.Unroutable));
		await settle();
		expect(sub.tryRecvGroup()).toBeUndefined();
		expect(sub.closed.peek()).toBeUndefined();

		const tb = copy(b);
		const disposeB = await swap();
		tb.write(1n);
		expect(drain(sub)).toEqual([1n]);

		sub.close();
		disposeB();
		close();
	});
}

// Mirrors `an_unroutable_route_strands_the_track_until_the_table_moves` in rs/moq-net/src/model/front/tests.rs:
// the same route winning again once the table moves asks it afresh.
test("a read stranded on a route asks it again once the table moves", async () => {
	const { origin, a, b, active, request, close } = await setup();
	const first = copy(a);
	const sub = active.track("seq").subscribe();
	first.write(0n);
	await settle();
	expect(drain(sub)).toEqual([0n]);

	hooks.abortTrack(first.producer, new StreamError(StreamCode.Unroutable));
	await settle();
	// The route could serve again, but reading the handle is no news: the read keeps waiting.
	const second = copy(a);
	second.write(1n);
	expect(request.active.peek()).toBe(active);
	await settle();
	expect(sub.tryRecvGroup()).toBeUndefined();
	expect(sub.closed.peek()).toBeUndefined();

	// A dearer route of the identity moves the table while the same route still wins.
	const disposeB = serve(origin, b, 10n);
	await settle();
	await settle();
	expect(drain(sub)).toEqual([1n]);

	sub.close();
	disposeB();
	close();
});

// Mirrors `a_loss_after_the_table_moved_asks_again_at_once` in rs/moq-net/src/model/front/tests.rs:
// the route's news can overtake its loss, so a table that moved since the copy was asked is the news
// the read would wait for, and it asks again at once; a loss with no move since still waits.
test("a copy that loses its route after the table moved asks it again at once", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const first = copy(a);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	first.write(0n);
	await settle();
	expect(drain(sub)).toEqual([0n]);

	// The relay's route news lands before the reset it sent with it.
	front.moved();
	await settle();
	hooks.abortTrack(first.producer, new StreamError(StreamCode.Unroutable));
	const second = copy(a);
	second.write(1n);
	expect((await sub.recvGroup())?.start).toBe(1n);

	// No move since the read asked again: the next loss waits for one.
	hooks.abortTrack(second.producer, new StreamError(StreamCode.Unroutable));
	const third = copy(a);
	third.write(2n);
	await settle();
	expect(sub.tryRecvGroup()).toBeUndefined();
	await settle();
	expect(sub.tryRecvGroup()).toBeUndefined();
	expect(sub.closed.peek()).toBeUndefined();
	front.moved();
	await settle();
	expect(drain(sub)).toEqual([2n]);

	sub.close();
	front.consumer.close();
	a.close();
});

// Mirrors `a_minted_claim_strands_and_asks_again_on_unroutable` in rs/moq-net/src/model/front/tests.rs:
// a lite-07 claim carrying a minted identity (bridged from lite-06) still strands on Unroutable and
// asks again once the table moves, while non-unroutable errors after delivery still abort it.
test("a minted claim strands on unroutable and asks again once the table moves", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const first = copy(a);
	front.serve(a.consume(), false, true, {}, false);
	const sub = front.consumer.track("seq").subscribe();
	first.write(0n);
	await settle();
	expect(drain(sub)).toEqual([0n]);

	// Unroutable after a table move asks again at once.
	front.moved();
	await settle();
	hooks.abortTrack(first.producer, new StreamError(StreamCode.Unroutable));
	const second = copy(a);
	second.write(1n);
	expect((await sub.recvGroup())?.start).toBe(1n);

	// Unroutable with no move since waits until the table moves.
	hooks.abortTrack(second.producer, new StreamError(StreamCode.Unroutable));
	const third = copy(a);
	third.write(2n);
	await settle();
	expect(sub.tryRecvGroup()).toBeUndefined();
	expect(sub.closed.peek()).toBeUndefined();
	front.moved();
	await settle();
	expect(drain(sub)).toEqual([2n]);

	// A non-unroutable failure after delivery still ends a minted identity rather than resubscribing.
	hooks.abortTrack(third.producer, new StreamError(StreamCode.Cancel));
	await expect(sub.recvGroup()).rejects.toBeInstanceOf(StreamError);
	expect(sub.closed.peek()).toBeInstanceOf(StreamError);

	// One-shot track.info() on a minted claim propagates non-unroutable failures at once.
	const infoReq = wireOf(a).requested();
	const info = front.consumer.track("other").info();
	const asked = await infoReq;
	if (!asked) throw new Error("expected track info request");
	asked.reject(new StreamError(StreamCode.Cancel));
	await expect(info).rejects.toBeInstanceOf(StreamError);

	// One-shot track.info() also propagates Unroutable at once when the claim lost the path.
	const lostFront = new Front(() => true);
	lostFront.serve(a.consume(), false, true, {}, false);
	const lostReq = wireOf(a).requested();
	const lostInfo = lostFront.consumer.track("lost").info();
	const lostAsked = await lostReq;
	if (!lostAsked) throw new Error("expected lost track info request");
	lostAsked.reject(new StreamError(StreamCode.Unroutable));
	await expect(lostInfo).rejects.toBeInstanceOf(StreamError);
	lostFront.consumer.close();

	sub.close();
	front.consumer.close();
	a.close();
});

for (const [kind, carried, outside] of [
	["carried claim", true, false],
	["minted claim", false, false],
	["carried claim with only an out-of-range group", true, true],
] as const) {
	test(`finished() rejects a refusal after metadata without a cursor read (${kind})`, async () => {
		const front = new Front();
		const a = new BroadcastProducer();
		const first = copy(a);
		front.serve(a.consume(), false, true, {}, carried);
		const sub = front.consumer.track("seq").subscribe(outside ? { ranges: [{ start: 0n, end: 10n }] } : undefined);
		await sub.info();
		const finished = sub.finished();
		if (outside) first.write(20n);
		const failure = new StreamError(StreamCode.Cancel);
		hooks.abortTrack(first.producer, failure);
		expect(await isPending(finished)).toBe(false);
		await expect(finished).rejects.toBe(failure);

		sub.close();
		front.consumer.close();
		a.close();
	});
}

for (const carried of [false, true]) {
	test(`a ${carried ? "carried" : "minted"} claim first delivers a buffered group after abort`, async () => {
		const front = new Front();
		const a = new BroadcastProducer();
		const first = copy(a);
		front.serve(a.consume(), false, true, {}, carried);
		const sub = front.consumer.track("seq").subscribe({ ranges: [{ order: "ascending" }] });
		first.write(0n);
		const failure = new StreamError(StreamCode.Cancel);
		hooks.abortTrack(first.producer, failure);
		await settle();
		const finished = sub.finished();
		expect(await isPending(finished)).toBe(carried);
		expect((await sub.recvGroup())?.start).toBe(0n);
		if (carried) {
			expect(sub.closed.peek()).toBeUndefined();
			const again = copy(a);
			const recv = sub.recvGroup();
			again.write(1n);
			again.producer.finish();
			expect((await recv)?.start).toBe(1n);
			await finished;
		} else {
			await expect(finished).rejects.toBe(failure);
			expect(sub.closed.peek()).toBe(failure);
		}
		sub.close();
		front.consumer.close();
		a.close();
	});
}

test("a lost minted claim settles closed while unread groups still drain", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const first = copy(a);
	front.serve(a.consume(), false, true, {}, false);
	const sub = front.consumer.track("seq").subscribe({ ranges: [{ order: "ascending" }] });
	first.write(0n);
	expect((await sub.recvGroup())?.start).toBe(0n);
	first.write(1n);
	first.write(2n);
	const failure = new StreamError(StreamCode.Cancel);
	hooks.abortTrack(first.producer, failure);
	await settle();
	expect(sub.closed.peek()).toBe(failure);
	expect((await sub.recvGroup())?.start).toBe(1n);

	// A later route cannot revive the failed subscription or replace its backlog.
	const b = new BroadcastProducer();
	const second = copy(b);
	front.serve(b.consume(), false, true, {}, false);
	second.write(3n);
	await settle();
	const buffered = defined(await sub.recvGroup());
	expect(buffered.start).toBe(2n);
	expect(dec.decode((await buffered.readFrame())?.payload)).toBe("2.0");
	const end = buffered.readFrame();
	expect(await isPending(end)).toBe(false);
	expect(await end).toBeUndefined();
	await expect(sub.recvGroup()).rejects.toBe(failure);

	sub.close();
	front.consumer.close();
	a.close();
	b.close();
});

test("a resumed non-carried copy dropped after delivery settles completion without a cursor read", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const first = copy(a);
	front.serve(a.consume(), false, true, {}, false);
	const sub = front.consumer.track("seq").subscribe({ ranges: [{ order: "ascending" }] });
	first.write(0n);
	expect((await sub.recvGroup())?.start).toBe(0n);

	const second = copy(b);
	front.serve(b.consume(), false, true, {}, false);
	second.write(1n);
	expect((await sub.recvGroup())?.start).toBe(1n);
	expect(await sub.largest()).toEqual({ group: 1n, frame: 0 });
	const finished = sub.finished();
	const largest = sub.largest();
	second.producer.close();

	await expect(finished).rejects.toBeInstanceOf(Dropped);
	expect(await largest).toBeUndefined();
	expect(sub.closed.peek()).toBeInstanceOf(Dropped);

	sub.close();
	front.consumer.close();
	a.close();
	b.close();
});

// A copy failing for good after it delivered ends the track for every reader of it, not only the
// track cursor: a group still read and a completion wait settle with the failure too. That is any
// loss under a minted claim's identity, and an unroutable or local Dropped one from the local
// broadcast. A carried identity's loss resubscribes instead.
for (const [kind, local, carried, makeFailure] of [
	["minted claim", false, false, () => new StreamError(StreamCode.Cancel)],
	["minted claim (Dropped)", false, false, () => new Dropped()],
	["local broadcast", true, true, () => new StreamError(StreamCode.Unroutable)],
	["local broadcast (Dropped)", true, true, () => new Dropped()],
	["carried claim", false, true, () => new StreamError(StreamCode.Cancel)],
	["carried claim (Dropped)", false, true, () => new Dropped()],
] as const) {
	for (const groupFirst of [true, false]) {
		test(`a ${kind}'s copy failing after delivery (${groupFirst ? "group" : "track"} first) ${carried && !local ? "resubscribes" : "ends every read"}`, async () => {
			const front = new Front();
			const a = new BroadcastProducer();
			const first = copy(a);
			front.serve(a.consume(), local, !local, {}, carried);
			const sub = front.consumer.track("seq").subscribe();
			const open = first.write(0n, 1, false);
			const group = await sub.recvGroup();
			if (!group) throw new Error("expected group 0");
			expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");

			const next = group.readFrame();
			const finished = sub.finished();
			// Handled before they settle; each is asserted below.
			for (const read of [next, finished]) read.catch(() => {});
			const failure = makeFailure();
			// A route asked again answers with a fresh copy, whichever read asks it.
			let again: ReturnType<typeof copy> | undefined;
			const fail = [
				() => hooks.abortGroup(open, failure),
				() => {
					hooks.abortTrack(first.producer, failure);
					if (carried && !local) again = copy(a);
				},
			];
			for (const step of groupFirst ? fail : fail.reverse()) {
				step();
				await settle();
			}

			if (carried && !local) {
				// The track waits for the route asked again.
				expect(await isPending(finished)).toBe(true);
				expect(sub.closed.peek()).toBeUndefined();
				if (!again) throw new Error("the route has no fresh copy");
				const recv = sub.recvGroup();
				again.write(1n);
				again.producer.finish();
				expect((await recv)?.start).toBe(1n);
				expect(await finished).toBeDefined();
			} else {
				expect(await isPending(next)).toBe(false);
				expect(await isPending(finished)).toBe(false);
				await expect(next).rejects.toBeInstanceOf(Error);
				await expect(finished).rejects.toBe(failure);
				expect(sub.closed.peek()).toBe(failure);
				await expect(sub.recvGroup()).rejects.toBe(failure);
			}

			sub.close();
			front.consumer.close();
			a.close();
		});
	}
}

// A copy a group's read moved onto delivered through that read alone: its later loss under a minted
// claim's identity still ends the track, with no read of the track's own asking for a group.
test("a minted claim's copy that delivered only to a moved group read ends the track once lost", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const first = copy(a);
	const { route } = counted(a, () => Promise.reject(new StreamError(StreamCode.Unroutable)));
	front.serve(route, false, true, {}, false);
	const sub = front.consumer.track("seq").subscribe();
	const open = first.write(0n, 1, false);
	const group = await sub.recvGroup();
	if (!group) throw new Error("expected group 0");
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");

	// The route loses it after the table moved, so the group's read asks it again.
	front.moved();
	await settle();
	const moved = group.readFrame();
	hooks.abortGroup(open, new StreamError(StreamCode.Unroutable));
	await settle();
	hooks.abortTrack(first.producer, new StreamError(StreamCode.Unroutable));
	const second = copy(a);
	const reopened = second.write(0n, 2, false);
	expect(dec.decode((await moved)?.payload)).toBe("0.1");

	const next = group.readFrame();
	const finished = sub.finished();
	for (const read of [next, finished]) read.catch(() => {});
	const failure = new StreamError(StreamCode.Cancel);
	hooks.abortGroup(reopened, failure);
	hooks.abortTrack(second.producer, failure);
	await settle();
	expect(await isPending(next)).toBe(false);
	expect(await isPending(finished)).toBe(false);
	await expect(finished).rejects.toBe(failure);

	sub.close();
	front.consumer.close();
	a.close();
});

for (const [carried, order] of [
	[true, "cached"],
	[false, "cached"],
	[true, "late track failure"],
	[false, "late cache FIN"],
	[true, "only FIN missing"],
] as const) {
	test(`a lost ${carried ? "carried" : "minted"} claim continues from a replaced copy through EOF (${order})`, async () => {
		const front = new Front();
		const a = new BroadcastProducer();
		const b = new BroadcastProducer();
		const older = copy(a);
		front.serve(a.consume(), false, true, {}, carried);
		const sub = front.consumer.track("seq").subscribe();
		// Group 0 stays read, which keeps the older copy subscribed once the newer one serves.
		older.write(0n, 1, false);
		const leased = await sub.recvGroup();
		if (leased?.start !== 0n) throw new Error("expected group 0");
		const newer = copy(b);
		front.serve(b.consume(), false, true, {}, carried);
		const delivered = order === "only FIN missing" ? 3 : 1;
		const open = newer.write(1n, delivered, false);
		const group = await sub.recvGroup();
		if (group?.start !== 1n) throw new Error("expected group 1");
		for (let i = 0; i < delivered; i++) expect(dec.decode((await group.readFrame())?.payload)).toBe(`1.${i}`);
		const cached = older.write(1n, 3, order !== "late cache FIN");
		await settle();

		const next = group.readFrame();
		const failure = new StreamError(StreamCode.Cancel);
		hooks.abortGroup(open, failure);
		if (order !== "late track failure") hooks.abortTrack(newer.producer, failure);
		if (delivered === 1) {
			expect(dec.decode((await next)?.payload)).toBe("1.1");
			if (order === "late track failure") hooks.abortTrack(newer.producer, failure);
			if (order === "late cache FIN") cached.finish();
			expect(dec.decode((await group.readFrame())?.payload)).toBe("1.2");
		}
		expect(await (delivered === 1 ? group.readFrame() : next)).toBeUndefined();

		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
}

// A reader reading a group's frames polls only the group, so the group read is what sees its copy
// cut short: it still asks the route again once the table moved.
test("a group cut short by a loss after the table moved continues on the route asked again", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const first = copy(a);
	// Between routes, it refuses the rest until its track is asked again.
	const { route } = counted(a, () => Promise.reject(new StreamError(StreamCode.Unroutable)));
	front.serve(route);
	const sub = front.consumer.track("seq").subscribe();
	const open = first.write(0n, 1, false);
	const group = await sub.recvGroup();
	if (!group) throw new Error("expected group 0");
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");

	front.moved();
	await settle();
	const next = group.readFrame();
	// The group's reset lands before the subscription's.
	hooks.abortGroup(open, new StreamError(StreamCode.Unroutable));
	await settle();
	hooks.abortTrack(first.producer, new StreamError(StreamCode.Unroutable));
	copy(a).write(0n, 3);
	expect(dec.decode((await next)?.payload)).toBe("0.1");
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.2");
	expect(await group.readFrame()).toBeUndefined();

	sub.close();
	front.consumer.close();
	a.close();
});

// Each copy was reset with its next frame cut short: the read takes every frame some copy holds whole
// once, then fails for good rather than trading the group between them.
for (const lagging of [false, true]) {
	test(`a group reset on every route ends past its last whole frame (lagging=${lagging})`, async () => {
		const front = new Front();
		const sources = [0, 1, 2].map(() => new BroadcastProducer());
		const groups: GroupProducer[] = [];
		let group: GroupConsumer | undefined;
		let sub: track.Subscriber | undefined;
		const read = async () => dec.decode((await defined(group).readFrame())?.payload);
		for (const [at, source] of sources.entries()) {
			const open = copy(source).write(0n, at + 1, false);
			groups.push(open);
			front.serve(source.consume());
			sub ??= front.consumer.track("seq").subscribe({ ranges: [{ start: { live: { min: null, max: null } } }] });
			await settle();
			group ??= defined(await sub.recvGroup());
			if (at === 0 || !lagging) expect(await read()).toBe(`0.${at}`);
		}
		for (const [at, open] of groups.entries()) {
			const next = enc.encode(`0.${at + 1}`);
			const cut = open.createFrame({ size: next.length, timestamp: Timestamp.unscaled(0n) });
			cut.write(next.subarray(0, 1));
			open.abort();
		}
		await settle();
		if (lagging) for (const at of [1, 2]) expect(await read()).toBe(`0.${at}`);
		for (let i = 0; i < 2; i++) await expect(defined(group).readFrame()).rejects.toBeInstanceOf(Error);
		expect(await defined(group).closed).toBeInstanceOf(Error);

		sub?.close();
		front.consumer.close();
		for (const source of sources) source.close();
	});
}

// A track's properties asked outside any read follow the same rule: a loss after the table moved
// since the ask is asked again at once.
test("a properties request lost after the table moved asks the route again at once", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const requested = wireOf(a).requested();
	front.serve(a.consume());
	const info = front.consumer.track("seq").info();
	const first = await requested;
	if (!first) throw new Error("expected on-demand track request");

	front.moved();
	const again = wireOf(a).requested();
	first.reject(new StreamError(StreamCode.Unroutable));
	const second = await again;
	if (!second) throw new Error("expected the route asked again");
	second.accept();
	expect(await info).toBeDefined();

	front.consumer.close();
	a.close();
});

test("a route-failed served lookup does not block a healthy replacement", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const aConsumer = a.consume();
	const original = wireOf(aConsumer).resolveTrackInfo;
	overrideBroadcastWire(aConsumer, {
		resolveTrackInfo: async (name, signal) => {
			await original(name, signal);
			throw new StreamError(StreamCode.Unroutable);
		},
	});
	defined(b.createTrack("seq", INFO));
	const track = front.consumer.track("seq");
	front.serve(aConsumer);
	const sub = track.subscribe();
	copy(a).write(0n);
	await settle();
	front.serve(b.consume());
	expect(await track.info()).toMatchObject(INFO);
	sub.close();
	front.consumer.close();
	a.close();
	b.close();
});

// Mirrors `a_pending_takeover_leaves_a_stranded_track_waiting` in rs/moq-net/src/model/front/tests.rs:
// the table moving toward a cheaper route that has yet to answer is no news for the stranded one.
for (const answers of [true, false]) {
	test(`a read stranded on a route waits out a takeover still pending, until it ${answers ? "answers" : "leaves"}`, async () => {
		const { origin, a, b, active, close } = await setup();
		const first = copy(a);
		const sub = active.track("seq").subscribe();
		first.write(0n);
		await settle();
		expect(drain(sub)).toEqual([0n]);

		hooks.abortTrack(first.producer, new StreamError(StreamCode.Unroutable));
		await settle();
		expect(sub.tryRecvGroup()).toBeUndefined();
		// The stranded route could serve again, but a cheaper one is announced and has not answered.
		const second = copy(a);
		second.write(1n);
		const next = wireOf(origin).receive(path, WireRoute.normalize({ identity: IDENTITY, cost: 1n }));
		const asked = next.requested();
		await settle();
		await settle();
		expect(sub.tryRecvGroup()).toBeUndefined();
		expect(sub.closed.peek()).toBeUndefined();

		if (answers) {
			// It answers, and takes over.
			const tb = copy(b);
			const { value: pending } = await asked.next();
			pending.serve(b.consume());
			await settle();
			await settle();
			tb.write(2n);
			await settle();
			expect(drain(sub)).toEqual([2n]);
		} else {
			// It leaves first: the stranded route wins again, which is the news the read waited for.
			next.close();
			await settle();
			await settle();
			expect(drain(sub)).toEqual([1n]);
		}

		sub.close();
		next.close();
		close();
	});
}

// The same, after another identity won the path: the request leaves the table, and its own
// identity's takeover leaving is still the news the stranded read waits for.
test("a read stranded on a route asks it again once a pending takeover leaves, after another identity won", async () => {
	const { origin, a, active, close } = await setup();
	const first = copy(a);
	const sub = active.track("seq").subscribe();
	first.write(0n);
	await settle();
	expect(drain(sub)).toEqual([0n]);

	hooks.abortTrack(first.producer, new StreamError(StreamCode.Unroutable));
	await settle();
	expect(sub.tryRecvGroup()).toBeUndefined();
	const second = copy(a);
	second.write(1n);
	const next = wireOf(origin).receive(path, WireRoute.normalize({ identity: IDENTITY, cost: 1n }));
	await settle();
	const newer = wireOf(origin).receive(path, WireRoute.normalize({ identity: NEWER, cost: 1n }));
	await settle();
	await settle();
	expect(sub.tryRecvGroup()).toBeUndefined();

	// The takeover leaves: the stranded route wins its identity again.
	next.close();
	await settle();
	await settle();
	expect(drain(sub)).toEqual([1n]);
	expect(sub.closed.peek()).toBeUndefined();

	sub.close();
	newer.close();
	close();
});

// Mirrors the refusal half of `a_stranded_track_still_draining_asks_again_when_the_table_moves` in
// rs/moq-net/src/model/front/tests.rs: a replacement refusing the track as unroutable judged its route.
test("a replacement that refuses a track as unroutable is asked again once the table moves, the replaced copy feeding meanwhile", async () => {
	const front = new Front();
	const [a, b] = [new BroadcastProducer(), new BroadcastProducer()];
	const ta = copy(a);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	ta.write(0n);
	await settle();
	expect(drain(sub)).toEqual([0n]);

	const requested = wireOf(b).requested();
	front.serve(b.consume());
	const request = await requested;
	if (!request) throw new Error("expected on-demand track request");
	request.reject(new StreamError(StreamCode.Unroutable));
	await settle();
	ta.write(1n);
	await settle();
	expect(drain(sub)).toEqual([1n]);

	const tb = copy(b);
	tb.write(2n);
	front.moved();
	await settle();
	expect(drain(sub)).toEqual([2n]);
	expect(sub.closed.peek()).toBeUndefined();

	sub.close();
	front.consumer.close();
	for (const broadcast of [a, b]) broadcast.close();
});

// A concluded front has no route left to move: the copy that serves it losing its route ends the
// read rather than strand it, even when it serves again after a replacement failed.
test("a concluded front's copy that loses its route ends the read", async () => {
	const front = new Front();
	const [a, b] = [new BroadcastProducer(), new BroadcastProducer()];
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	ta.write(0n);
	await settle();
	expect(drain(sub)).toEqual([0n]);

	front.serve(b.consume());
	await settle();
	hooks.abortTrack(tb.producer, new StreamError(StreamCode.Unroutable));
	front.conclude();
	await settle();
	ta.write(1n);
	await settle();
	expect(drain(sub)).toEqual([1n]);

	hooks.abortTrack(ta.producer, new StreamError(StreamCode.Unroutable));
	await settle();
	let ended: unknown;
	try {
		sub.tryRecvGroup();
	} catch (err) {
		ended = err;
	}
	expect(ended).toBeInstanceOf(StreamError);

	sub.close();
	front.consumer.close();
	for (const broadcast of [a, b]) broadcast.close();
});

// Mirrors `a_stranded_track_still_draining_asks_again_when_the_table_moves` in rs/moq-net/src/model/front/tests.rs.
test("a replacement that loses its route is asked again once the table moves, the replaced copy feeding meanwhile", async () => {
	const front = new Front();
	const [a, b] = [new BroadcastProducer(), new BroadcastProducer()];
	const ta = copy(a);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	ta.write(0n);
	await settle();
	expect(drain(sub)).toEqual([0n]);

	const lost = copy(b);
	front.serve(b.consume());
	await settle();
	hooks.abortTrack(lost.producer, new StreamError(StreamCode.Unroutable));
	await settle();
	ta.write(1n);
	await settle();
	expect(drain(sub)).toEqual([1n]);

	const tb = copy(b);
	tb.write(2n);
	front.moved();
	await settle();
	expect(drain(sub)).toEqual([2n]);
	expect(sub.closed.peek()).toBeUndefined();

	sub.close();
	front.consumer.close();
	for (const broadcast of [a, b]) broadcast.close();
});

// Mirrors `a_drained_copy_lost_as_unroutable_waits_on_the_serving_source` in rs/moq-net/src/model/front/tests.rs.
test("a replaced copy that loses its route after its replacement did waits on the serving source", async () => {
	const front = new Front();
	const [a, b] = [new BroadcastProducer(), new BroadcastProducer()];
	const ta = copy(a);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	ta.write(0n);
	await settle();
	expect(drain(sub)).toEqual([0n]);

	const lost = copy(b);
	front.serve(b.consume());
	await settle();
	hooks.abortTrack(lost.producer, new StreamError(StreamCode.Unroutable));
	await settle();
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.Unroutable));
	await settle();
	expect(sub.tryRecvGroup()).toBeUndefined();
	expect(sub.closed.peek()).toBeUndefined();

	// The serving source could serve again, but reading it is no news: the read keeps waiting.
	const tb = copy(b);
	tb.write(1n);
	await settle();
	expect(sub.tryRecvGroup()).toBeUndefined();

	front.moved();
	await settle();
	expect(drain(sub)).toEqual([1n]);

	sub.close();
	front.consumer.close();
	for (const broadcast of [a, b]) broadcast.close();
});

// Mirrors `a_drained_copy_lost_as_unroutable_leaves_the_serving_refusal_standing` in rs/moq-net/src/model/front/tests.rs.
test("a replaced copy that loses its route leaves its replacement's refusal standing", async () => {
	const front = new Front();
	const [a, b] = [new BroadcastProducer(), new BroadcastProducer()];
	const ta = copy(a);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	await settle();

	// The replacement has no such track.
	front.serve(b.consume());
	await settle();
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.Unroutable));
	await settle();
	let ended: unknown;
	try {
		sub.tryRecvGroup();
	} catch (err) {
		ended = err;
	}
	expect(ended).toBeInstanceOf(Error);
	expect(routeFailed(ended as Error)).toBe(false);

	front.consumer.close();
	for (const broadcast of [a, b]) broadcast.close();
});

// A local broadcast's word on a track is its verdict: no route news can overtake it.
test("a local broadcast failing a track as unroutable ends the read", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const ta = copy(a);
	front.serve(a.consume(), true);
	const sub = front.consumer.track("seq").subscribe();
	ta.write(0n);
	await settle();
	expect(drain(sub)).toEqual([0n]);

	hooks.abortTrack(ta.producer, new StreamError(StreamCode.Unroutable));
	await settle();
	expect(() => sub.tryRecvGroup()).toThrow();

	front.consumer.close();
	a.close();
});

test("between routes a reader keeps reading the copy it has", async () => {
	const { origin, a, b, active, request, disposeA, close } = await setup();
	const ta = copy(a);
	const tb = copy(b);
	const sub = active.track("seq").subscribe();
	ta.write(0n);
	expect(drain(sub)).toEqual([0n]);

	// The next route has not answered when the old one is retracted.
	const next = wireOf(origin).receive(path, WireRoute.normalize({ identity: IDENTITY, cost: 1n }));
	const asked = next.requested();
	disposeA();
	await settle();
	expect(request.active.peek()).toBe(active);
	expect(drain(sub)).toEqual([]);
	ta.write(1n);
	expect(drain(sub)).toEqual([1n]);

	const { value: pending } = await asked.next();
	pending.serve(b.consume());
	await settle();
	await settle();
	tb.write(1n);
	tb.write(2n);
	// The retracted copy is read until the next one delivers.
	await settle();
	expect(drain(sub)).toEqual([2n]);

	sub.close();
	next.close();
	close();
});

test("a parked front that concludes without a replacement leaves its reader unroutable", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const ta = copy(a);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
	});
	ta.write(0n);
	expect(drain(sub)).toEqual([0n]);
	await settle();
	front.park();
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
	await settle();
	expect(drain(sub)).toEqual([]);
	front.conclude();
	await expect(sub.finished()).rejects.toMatchObject({ code: StreamCode.Unroutable });
	await expect(sub.recvGroup()).rejects.toMatchObject({ code: StreamCode.Unroutable });
});

test("an unbounded read asks again for a group a drained replaced copy lacks", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	hooks.receiveTrack(ta.producer);
	hooks.receiveTrack(tb.producer);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: Duration.secs(3600) } }));
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	for (const key of [0n, 1n, 2n, 4n]) ta.write(key);
	expect(drain(sub).sort()).toEqual([0n, 1n, 2n, 4n]);
	front.serve(b.consume());
	await settle();
	// The new live feed starts at 4. Only a fill can deliver 3.
	hooks.startTrack(tb.producer, { start: 4n, requested: 4n });
	tb.write(5n);
	expect(drain(sub)).toEqual([5n]);
	hooks.dropTrackGroups(ta.producer, 3n, 4n, { reason: "drop" });
	ta.write(5n); // The old copy declares the same end, past the replacement's group 5.
	ta.producer.finish();
	await settle();
	expect(drain(sub)).toEqual([]);
	expect([...(tb.producer.subscription.peek()?.placed?.values() ?? [])]).toContain(3n);
	tb.write(3n);
	expect(drain(sub)).toEqual([3n]);
});

test("a parked front keeps its readers on the copy they have", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	ta.write(0n);
	expect(drain(sub)).toEqual([0n]);

	// Nothing still reads group 0 from it.
	await settle();
	front.park();
	expect(drain(sub)).toEqual([]);
	ta.write(1n);
	expect(drain(sub)).toEqual([1n]);

	// Spliced in once its copy proves compatible.
	front.serve(b.consume());
	await settle();
	tb.write(1n);
	tb.write(2n);
	expect(drain(sub)).toEqual([2n]);

	sub.close();
	front.consumer.close();
	a.close();
	b.close();
});

test("a routed fetch returns a fill handler's refusal while the route stays live", async () => {
	const front = new Front();
	const source = new BroadcastProducer();
	const { producer } = copy(source);
	const requests = producer.requests();
	front.serve(source.consume());
	defer(() => {
		requests.close();
		front.consumer.close();
		source.close();
	});
	const fetching = front.consumer.track("seq").fetchGroup(5n);
	void fetching.catch(() => {});
	const fill = defined(await requests.requestedFill());
	const refusal = new StreamError(StreamCode.Cancel, { message: "storage busy" });
	fill.refuseGroups(5n, 6n, refusal);
	fill.close();
	expect(await isPending(fetching)).toBe(false);
	await expect(fetching).rejects.toBe(refusal);
});

test("a routed fetch waits for the next route after an upstream fill fails", async () => {
	class Remote extends BroadcastConsumer {
		// biome-ignore lint/complexity/noUselessConstructor: construct a wire-backed broadcast
		constructor() {
			super();
		}
	}

	const front = new Front();
	const remote = new Remote();
	const replacement = new BroadcastProducer();
	copy(replacement).write(5n);
	front.serve(remote);
	defer(() => {
		front.consumer.close();
		remote.close();
		replacement.close();
	});
	const fetching = front.consumer.track("seq").fetchGroup(5n);
	void fetching.catch(() => {});
	const request = defined(await wireOf(remote).requested());
	const track = request.accept(INFO);
	hooks.receiveTrack(track);
	const requests = track.requests();
	try {
		// A fetch sharing a lite-07 subscription asks that copy's fill handler.
		const fill = defined(await requests.requestedFill());
		fill.refuseGroups(5n, 6n, new StreamError(StreamCode.Cancel));
		fill.close();
		expect(await isPending(fetching)).toBe(true);

		front.serve(replacement.consume());
		const group = await fetching;
		expect(dec.decode((await group.readFrame())?.payload)).toBe("5.0");
		group.close();
	} finally {
		requests.close();
	}
});

test("a limited fetch continues on the next route up to its limit", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const stalled = copy(a).write(5n, 1, false);
	copy(b);
	const { route, asked } = counted(b, (_, options) => {
		expect(options).toMatchObject({ frameLimit: 2, frameStart: 1 });
		const rest = new GroupProducer(5n);
		hooks.startGroup(rest, 1);
		rest.writeFrame({ payload: enc.encode("5.1"), timestamp: Timestamp.unscaled(5n) });
		// A slice ends without naming the group's end.
		rest.finish();
		return rest.consume();
	});
	front.serve(a.consume());
	const group = await front.consumer.track("seq").fetchGroup(5n, { frameLimit: 2 });
	expect(dec.decode((await group.readFrame())?.payload)).toBe("5.0");

	front.serve(route);
	hooks.abortGroup(stalled, new StreamError(StreamCode.SessionClosed));
	expect(dec.decode((await group.readFrame())?.payload)).toBe("5.1");
	expect(await group.readFrame()).toBeUndefined();
	expect(await group.closed).toBeNull();
	expect(asked).toEqual([5n]);

	front.consumer.close();
	a.close();
	b.close();
});

// Everything it asked for arrived, so losing the group afterwards costs it nothing.
test("a limited fetch that read its frames outlives the group's failure", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const arriving = copy(a).write(5n, 1, false);
	front.serve(a.consume());
	const group = await front.consumer.track("seq").fetchGroup(5n, { frameLimit: 1 });
	expect(dec.decode((await group.readFrame())?.payload)).toBe("5.0");
	hooks.abortGroup(arriving, new StreamError(StreamCode.SessionClosed));
	expect(await group.readFrame()).toBeUndefined();
	expect(await group.closed).toBeNull();
	front.consumer.close();
	a.close();
});

test("a fetched group continues from the next route once its own fails", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	const stalled = ta.write(5n, 1, false);
	front.serve(a.consume());
	const group = await front.consumer.track("seq").fetchGroup(5n);
	expect(dec.decode((await group.readFrame())?.payload)).toBe("5.0");

	tb.write(5n, 2);
	front.serve(b.consume());
	hooks.abortGroup(stalled, new StreamError(StreamCode.SessionClosed));
	expect(dec.decode((await group.readFrame())?.payload)).toBe("5.1");
	expect(await group.readFrame()).toBeUndefined();

	front.consumer.close();
	a.close();
	b.close();
});

// A wire answers a FETCH with a bare group, which carries no budget of its own: the publisher's
// max age alone judges it against a reader's copy of the route, as a Rust relay judges a fetch
// landed in that copy's cache, so a reader's narrower live max never makes it stale. Nothing newer
// is known before a reader subscribes one, and a fetch never does.
test.each([
	{ readers: "a live one", stale: false, bounded: false },
	{ readers: "a bounded one too", stale: false, bounded: true },
])("a group fetched over a wire goes stale only by the publisher's max age ($readers)", async ({ stale, bounded }) => {
	// Still until the test moves it: a scale-less track ages by arrival alone.
	const { clock } = manual();
	const front = new Front();
	const a = new BroadcastProducer();
	const ta = copy(a);
	ta.write(0n);
	const { route } = counted(a, (key) => {
		const answer = new GroupProducer(key);
		answer.writeFrame({ payload: enc.encode(`${key}.0`), timestamp: Timestamp.unscaled(answer.start) });
		answer.finish();
		return answer.consume();
	});
	front.serve(route);
	defer(() => {
		front.consumer.close();
		a.close();
	});
	const group = await front.consumer.track("seq").fetchGroup(0n);
	ta.write(1000n);
	await settle();
	// Fetch-only: nothing pulls the track, so nothing newer is known here.
	expect(ta.producer.demand().wanted.peek()).toBe(false);
	expect(group.expired.peek()).toBeUndefined();
	// Listening before any copy exists, so a copy subscribed later has to wake it.
	const verdict = new Promise<Error>((resolve) => void group.expired.then(resolve));

	// A reader of group 0 alone subscribes the first copy, and a live one whose own budget is
	// far wider the next.
	const first = bounded ? front.consumer.track("seq").subscribe({ ranges: [{ start: 0n, end: 0n }] }) : undefined;
	const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
	await settle();
	expect(group.expired.peek()).toBeUndefined();

	// Group 0's successor arrived at the copy a second ago.
	ta.write(2000n);
	await clock.advance(SECOND);
	if (stale) expect(await verdict).toMatchObject({ code: StreamCode.Old });
	else expect(await isPending(verdict)).toBe(true);

	first?.close();
	sub.close();
	group.close();
});

test("a replacement spliced before the first copy answers is still checked against it", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const old = defined(a.createTrack("seq", { priority: 1 }));
	defined(b.createTrack("seq", { priority: 2 }));
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	// Swapped in the same turn, before the first copy's info committed anywhere.
	front.serve(b.consume());
	await settle();
	expect((await sub.info()).priority).toBe(1);

	hooks.abortTrack(old, new StreamError(StreamCode.SessionClosed));
	await settle();
	expect(() => sub.tryRecvGroup()).toThrow("changed its properties");

	sub.close();
	front.consumer.close();
	a.close();
	b.close();
});

// A front's key-order reader holds back a gap above a time start its serving copy still waits to
// place, as a plain reader does: the group containing it may land below the gap.
test("a front's ordered reader holds a gap above a waiting time start", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const ta = copy(a);
	hooks.receiveTrack(ta.producer);
	front.serve(a.consume());
	ta.write(2000n);
	hooks.dropTrackGroups(ta.producer, 1500n, 1600n, { reason: "drop" });
	const ordered = front.consumer
		.track("seq")
		.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 1500n }] }))
		.ordered();
	const read = () => {
		const out: string[] = [];
		for (let item = ordered.tryNextItem(); item; item = ordered.tryNextItem()) {
			if (item.kind === "group") out.push(`group ${item.group.start}`);
			else out.push(`gap ${item.start}..${item.end}`);
		}
		return out;
	};
	await settle();
	expect(read()).toEqual([]);
	// A parked read wakes once the start is placed.
	const next = ordered.nextItem();
	expect(await isPending(next)).toBe(true);
	hooks.timeStarts(ta.producer, [[1500n, 1000n]]);
	ta.write(1000n);
	hooks.skipTrackGroups(ta.producer, 1001n, 1500n);
	hooks.skipTrackGroups(ta.producer, 1600n, 2000n);
	const first = await next;
	expect(first?.kind === "group" ? first.group.start : first).toBe(1000n);
	expect(read()).toEqual(["gap 1500..1600", "group 2000"]);

	ordered.close();
	front.consumer.close();
	a.close();
});

test("an ordered reader takes a replaced copy's buffered group before the new copy's later one", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const ordered = front.consumer
		.track("seq")
		.subscribe(withMax({ delay: { max: Duration.millis(10_000) } }))
		.ordered();
	ta.write(0n);
	expect((await ordered.nextGroup())?.start).toBe(0n);

	// The old copy holds group 1 unread; the new one only has group 2.
	ta.write(1n);
	tb.write(2n);
	front.serve(b.consume());
	await settle();
	expect((await ordered.nextGroup())?.start).toBe(1n);
	expect((await ordered.nextGroup())?.start).toBe(2n);

	ordered.close();
	front.consumer.close();
	a.close();
	b.close();
});

// A group the window names under the local floor never lands on a copy, so it is no reason to hold
// an ordered copy's cursor on a group the window leaves out.
test("an ordered resumed reader owes no window group under its local floor", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	ta.write(10n);
	ta.write(100n, 1, false);
	front.serve(a.consume());
	const sub = front.consumer
		.track("seq")
		.subscribe(
			withMax({
				delay: { max: null },
				ranges: [
					{ start: 10n, end: 10n },
					{ start: 100n, end: 200n },
				],
			}),
		)
		.withRange({ start: { included: 60n } });
	const ordered = sub.ordered();
	defer(() => {
		ordered.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	await settle();
	// The window resolves before any group is read.
	expect(hooks.servingResolved(sub).map((range) => range?.start)).toEqual([10n, 100n]);
	// The replacement places time 100 at group 80, the newest it holds at or before it, which the
	// window leaves out. Group 10 is still owed, but under the local floor.
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
	tb.write(80n);
	tb.write(120n);
	front.serve(b.consume());
	await settle();
	expect(ordered.tryNextGroup()?.start).toBe(120n);
});

// A window group the replacement declares skipped never lands on it, so it is no reason to hold
// its ordered cursor on a group the window leaves out.
test("an ordered resumed reader owes no window group its copy declares skipped", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	ta.write(10n);
	ta.write(100n, 1, false);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe(
		withMax({
			delay: { max: null },
			ranges: [
				{ start: 10n, end: 30n },
				{ start: 100n, end: 200n },
			],
		}),
	);
	const ordered = sub.ordered();
	defer(() => {
		ordered.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	await settle();
	expect(ordered.tryNextGroup()?.start).toBe(10n);
	// The replacement places time 100 at group 80, which the window leaves out, and skips the
	// rest of the first range.
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
	hooks.skipTrackGroups(tb.producer, 11n, 31n);
	tb.write(80n);
	tb.write(120n);
	front.serve(b.consume());
	await settle();
	expect(ordered.tryNextGroup()?.start).toBe(120n);
});

// A failed copy receives nothing more, so a window group under its cursor is no reason to hold it:
// once no route is left to bring it, it hands out what it holds and its failure is judged.
test("an ordered resumed reader does not hold a failed copy for a group it can no longer receive", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	ta.write(10n);
	ta.write(100n, 1, false);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe(
		withMax({
			delay: { max: null },
			ranges: [
				{ start: 10n, end: 30n },
				{ start: 100n, end: 200n },
			],
		}),
	);
	const ordered = sub.ordered();
	defer(() => {
		ordered.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	await settle();
	expect(ordered.tryNextGroup()?.start).toBe(10n);
	// The replacement places time 100 at group 80, which the window leaves out, then fails
	// without 11 to 30 ever landing on it.
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
	tb.write(80n);
	tb.write(120n);
	front.serve(b.consume());
	await settle();
	hooks.abortTrack(tb.producer, new StreamError(StreamCode.SessionClosed));
	await settle();
	// Another route may still bring them, until none is left.
	expect(ordered.tryNextGroup()).toBeUndefined();
	front.conclude();
	await settle();
	expect(ordered.tryNextGroup()?.start).toBe(120n);
});

// An ordered read whose window still owes a group below the switch boundary, which the replaced
// copy may still deliver, waits for it past the replacement's groups, and wakes when it lands.
// Mirrors the Rust `a_key_order_read_holding_a_copy_wakes_when_the_owed_group_lands`.
test("an ordered resumed reader holding a copy wakes when the owed group lands", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	hooks.receiveTrack(ta.producer);
	ta.write(10n);
	ta.write(100n, 1, false);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe(
		withMax({
			delay: { max: null },
			ranges: [
				{ start: 10n, end: 30n },
				{ start: 100n, end: 200n },
			],
		}),
	);
	const ordered = sub.ordered();
	defer(() => {
		ordered.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	await settle();
	expect(ordered.tryNextGroup()?.start).toBe(10n);
	// The switch splits at 100, the largest group a holds; the window still owes the rest of
	// the first range below it, which a, capped at 100, may still deliver.
	tb.write(120n);
	front.serve(b.consume());
	await settle();
	const next = ordered.nextGroup();
	expect(await isPending(next)).toBe(true);
	ta.write(11n);
	expect(await isPending(next)).toBe(false);
	expect((await next)?.start).toBe(11n);
});

// A copy's take may pass the group it offered, such as one missing its head, and return a later one:
// the reader judges the group it got against its window, not the one offered.
test("a resumed reader drops a taken group outside its window when the offered one was passed", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	// Its publisher never says where the ranges start, so the replacement places them.
	hooks.receiveTrack(ta.producer);
	ta.write(10n);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe(
		withMax({
			delay: { max: null },
			ranges: [
				{ start: 10n, end: 10n },
				{ start: 100n, end: 200n },
			],
		}),
	);
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	await settle();
	// The switch splits at 10. The replacement holds group 10 from frame 1 only, which a bounded
	// copy gives up with no fill to ask, for group 80, and places time 100 at group 100, so the
	// window leaves 80 out.
	const tb = defined(b.createTrack("seq", { maxAge: null }));
	const tail = hooks.receiveGroup(tb, { start: 10n, offset: 1 });
	tail.writeFrame({ payload: enc.encode("10.1"), timestamp: Timestamp.unscaled(10n) });
	tail.finish();
	for (const key of [80n, 100n, 120n]) {
		const group = hooks.createEmpty(tb, key);
		group.writeFrame({ payload: enc.encode(`${key}.0`), timestamp: Timestamp.unscaled(key) });
		group.finish();
	}
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
	front.serve(b.consume());
	await settle();
	// Group 10 still goes out from the failed copy that holds it whole, once the replacement placed
	// its range; 80 never does.
	expect(drain(sub).sort((x, y) => (x < y ? -1 : x > y ? 1 : 0))).toEqual([10n, 100n, 120n]);
});

test("a routed read right after an update picks its group under the new preferences", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const ta = copy(a);
	front.serve(a.consume());
	const ordered = front.consumer
		.track("seq")
		.subscribe(withMax({ delay: { max: null } }))
		.ordered();
	defer(() => {
		ordered.close();
		front.consumer.close();
		a.close();
	});
	ta.write(0n);
	ta.write(1n);
	await settle();
	// The copy learns of the update a microtask later; the read must not pick under its old budget.
	ordered.update(withMax({ delay: { max: Duration.ZERO } }));
	expect(ordered.tryNextGroup()?.start).toBe(1n);
});

// The copy reports the owed key it passed to take the group above, and the reader returns that
// gap before the group, as a direct read of the same track does.
test("a routed ordered read returns the gap its copy passed to take a group", async () => {
	const { clock } = manual();
	const front = new Front();
	const a = new BroadcastProducer();
	const ta = copy(a);
	hooks.receiveTrack(ta.producer);
	front.serve(a.consume());
	const ordered = front.consumer
		.track("seq")
		.subscribe(joining(Duration.millis(1000)))
		.ordered();
	defer(() => {
		ordered.close();
		front.consumer.close();
		a.close();
	});
	ta.write(4n);
	expect((await ordered.nextItem())?.group?.start).toBe(4n);
	ta.write(6n);
	const held = ordered.nextItem();
	expect(await isPending(held)).toBe(true);
	await clock.advance(Duration.millis(1000));
	expect(await held).toMatchObject({ kind: "gap", start: 5n, end: 6n });
	expect((await ordered.nextItem())?.group?.start).toBe(6n);
});

// A gap the serving copy reported and the ordered read holds behind a lower group still owed
// stands across a switch: the replaced copy still delivers that group, and the gap follows it.
// Mirrors the Rust `a_replaced_copys_stale_gap_stands_once_the_read_widens`.
for (const [switched, widened] of [
	[true, true],
	[true, false],
	[false, false],
] as const) {
	test(`a front's ordered read returns a gap held behind an owed group (switched=${switched} widened=${widened})`, async () => {
		const front = new Front();
		const a = new BroadcastProducer();
		const b = new BroadcastProducer();
		// Timed copies presenting each group at its key in milliseconds.
		const [ta, tb] = [a, b].map((source) =>
			defined(source.createTrack("seq", { ...INFO, timescale: Timescale.MILLI })),
		);
		const write = (producer: typeof ta, key: bigint) => {
			const group = hooks.createEmpty(producer, key);
			group.writeFrame({ payload: enc.encode(`${key}`), timestamp: Timestamp.fromMillis(Number(key)) });
			group.finish();
		};
		hooks.receiveTrack(ta);
		const requests = ta.requests();
		front.serve(a.consume());
		write(ta, 998n);
		write(ta, 2000n);
		hooks.dropTrackGroups(ta, 1000n, 1500n, staleHole(10_000));
		const ordered = front.consumer
			.track("seq")
			.subscribe(withMax({ delay: { max: Duration.secs(1) } }))
			.withRange({ start: { included: 998n }, end: { excluded: 1500n } })
			.ordered();
		const read = () => {
			const out: string[] = [];
			for (let item = ordered.tryNextItem(); item; item = ordered.tryNextItem()) {
				if (item.kind === "group") out.push(`group ${item.group.start}`);
				else out.push(`gap ${item.start}..${item.end}`);
			}
			return out;
		};
		defer(() => {
			requests.close();
			ordered.close();
			front.consumer.close();
			a.close();
			b.close();
		});
		await settle();
		expect(read()).toEqual(["group 998"]);
		const fill = await requests.requestedFill();
		expect([fill?.start, fill?.end]).toEqual([1000n, 1500n]);
		fill?.refuseGroups(1000n, 1500n, new StreamError(StreamCode.Old));
		await settle();
		// The gap waits behind group 999.
		expect(read()).toEqual([]);

		if (switched) {
			// A newer route gives the run up for good, held back while the old one may deliver 999.
			front.serve(b.consume());
			hooks.dropTrackGroups(tb, 1000n, 1500n, { reason: "drop" });
			await settle();
			expect(read()).toEqual([]);
		}
		if (widened) {
			ordered.update(withMax({ delay: { max: null } }));
			await settle();
			expect(read()).toEqual([]);
		}
		write(ta, 999n);
		await settle();
		expect(read()).toEqual(["group 999", "gap 1000..1500"]);
	});
}

// Mirrors the Rust `a_fronts_held_group_waits_for_a_time_start_that_may_place_at_it`.
for (const placed of [2n, 4n]) {
	test(`a front's held group waits for a time start that may place at it (placed at ${placed})`, async () => {
		const front = new Front();
		const a = new BroadcastProducer();
		const ta = defined(a.createTrack("seq", { ...INFO, timescale: Timescale.MILLI }));
		const write = (key: bigint) => {
			const group = hooks.createEmpty(ta, key);
			group.writeFrame({ payload: enc.encode(`${key}`), timestamp: Timestamp.fromMillis(Number(key)) });
			group.finish();
		};
		hooks.receiveTrack(ta);
		front.serve(a.consume());
		const ordered = front.consumer
			.track("seq")
			.subscribe(withMax({ delay: { max: null } }))
			.ordered();
		const read = (most = Number.POSITIVE_INFINITY) => {
			const out: string[] = [];
			for (let item = out.length < most ? ordered.tryNextItem() : undefined; item; ) {
				out.push(item.kind === "group" ? `group ${item.group.start}` : `gap ${item.start}..${item.end}`);
				item = out.length < most ? ordered.tryNextItem() : undefined;
			}
			return out;
		};
		defer(() => {
			ordered.close();
			front.consumer.close();
			a.close();
		});
		write(0n);
		hooks.dropTrackGroups(ta, 1n, 2n, { reason: "drop" });
		write(2n);
		await settle();
		// Group 2 is held behind the gap.
		expect(read(2)).toEqual(["group 0", "gap 1..2"]);
		ordered.update(withMax({ delay: { max: null }, ranges: [{ start: 5n }] }));
		await settle();
		expect(read()).toEqual([]);
		hooks.timeStarts(ta, [[5n, placed]]);
		await settle();
		if (placed === 2n) expect(read()).toEqual(["group 2"]);
		else {
			hooks.skipTrackGroups(ta, 3n, 4n);
			write(4n);
			await settle();
			expect(read()).toEqual(["group 4"]);
		}
	});
}

for (const resolution of ["arrival", "drop", "other copy", "budget"] as const) {
	test(`an ordered resumed reader keeps an older copy's owed hole until ${resolution}`, async () => {
		const { clock } = manual();
		const front = new Front();
		const a = new BroadcastProducer();
		const b = new BroadcastProducer();
		const ta = copy(a);
		const tb = copy(b);
		hooks.receiveTrack(ta.producer);
		hooks.receiveTrack(tb.producer);
		front.serve(a.consume());
		const ordered = front.consumer
			.track("seq")
			.subscribe(joining(Duration.millis(1000)))
			.ordered();
		defer(() => {
			ordered.close();
			front.consumer.close();
			a.close();
			b.close();
		});
		ta.write(4n);
		expect((await ordered.nextGroup())?.start).toBe(4n);
		ta.write(6n);
		tb.write(7n);
		// The session reports where the range the front asked from time 4 started, as with its START.
		hooks.timeStarts(tb.producer, [[4n, 7n]]);
		hooks.startTrack(tb.producer, { start: 7n, requested: 4n });
		front.serve(b.consume());
		await settle();
		const held = ordered.nextGroup();
		expect(await isPending(held)).toBe(true);
		if (resolution === "arrival") ta.write(5n);
		if (resolution === "other copy") {
			tb.write(5n);
			tb.write(6n);
		}
		if (resolution === "drop") {
			hooks.dropTrackGroups(ta.producer, 5n, 6n, { reason: "old" });
			// The serving route the switch asked for 5 still owes it: a drop is only that route's.
			await settle();
			expect(await isPending(held)).toBe(true);
			hooks.dropTrackGroups(tb.producer, 5n, 6n, { reason: "old" });
		}
		if (resolution === "budget") await clock.advance(Duration.millis(1000));
		// The budget runs from when the serving copy held 7, past the boundary at 6: once it passed,
		// only 5 is given up, since 6 is held.
		const expected = {
			arrival: [5n, 6n, 7n],
			"other copy": [5n, 6n, 7n],
			drop: [6n, 7n],
			budget: [6n, 7n],
		}[resolution];
		expect((await held)?.start).toBe(expected[0]);
		for (const key of expected.slice(1)) expect((await ordered.nextGroup())?.start).toBe(key);
	});
}

test("a late subscriber's first route is checked against properties an earlier source gave", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	defined(a.createTrack("seq", { priority: 1 }));
	defined(b.createTrack("seq", { priority: 2 }));
	front.serve(a.consume());
	expect((await front.consumer.track("seq").info()).priority).toBe(1);

	// Nobody reads the track when the route moves, so nothing has been spliced yet.
	front.serve(b.consume());
	const sub = front.consumer.track("seq").subscribe();
	await settle();
	expect(() => sub.tryRecvGroup()).toThrow("changed its properties");

	sub.close();
	front.consumer.close();
	a.close();
	b.close();
});

test("a recovery fetch a later route supersedes is abandoned", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const c = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	const tc = copy(c);
	const stalled = ta.write(0n, 1, false);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	const group = sub.tryRecvGroup();
	if (!group) throw new Error("expected group 0");
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");

	// The next route does not have the group yet: recovery fetches it there and waits.
	front.serve(b.consume());
	await settle();
	hooks.abortGroup(stalled, new StreamError(StreamCode.SessionClosed));
	const read = group.readFrame();
	await settle();
	const fetching = tb.producer.demand().wanted.peek();

	// Another route has it cached: the group continues there, and the fetch from b stops.
	tc.write(0n, 2);
	front.serve(c.consume());
	expect(dec.decode((await read)?.payload)).toBe("0.1");
	sub.close();
	await settle();
	expect(fetching).toBe(true);
	expect(tb.producer.demand().wanted.peek()).toBe(false);

	front.consumer.close();
	a.close();
	b.close();
	c.close();
});

// With no successor or later writes, and the fetch for the rest still unanswered: whether
// the old route failed or only stalled.
for (const fails of [true, false]) {
	test.each(["drop", "abort"] as const)(
		`a resumed group ends with the serving route's %s${fails ? " once its old route failed" : ""}`,
		async (terminal) => {
			const front = new Front();
			const a = new BroadcastProducer();
			const b = new BroadcastProducer();
			const ta = copy(a);
			const tb = copy(b);
			// Neither route has the rest of group 0: request handlers hold a refetch from a, should the
			// failure land before b serves, and from b until b drops it.
			const pending = [ta.producer.requests(), tb.producer.requests()];
			const stalled = ta.write(0n, 1, false);
			front.serve(a.consume());
			const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: Duration.millis(60_000) } }));
			const group = sub.tryRecvGroup();
			if (!group) throw new Error("expected group 0");
			expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
			if (fails) hooks.abortGroup(stalled, new StreamError(StreamCode.SessionClosed));

			front.serve(b.consume());
			const read = group.readFrame();
			await settle();
			expect(await isPending(read)).toBe(true);
			expect(tb.producer.demand().wanted.peek()).not.toBeUndefined();

			const cut = new StreamError(StreamCode.app(6), { message: "cut" });
			if (terminal === "drop") hooks.dropTrackGroups(tb.producer, 0n, 1n, { reason: "drop" });
			else hooks.abortTrack(tb.producer, cut);
			expect(await isPending(read)).toBe(false);
			if (terminal === "drop") await expect(read).rejects.toMatchObject({ code: StreamCode.NotFound });
			else await expect(read).rejects.toBe(cut);

			for (const handler of pending) handler.close();
			sub.close();
			front.consumer.close();
			a.close();
			b.close();
		},
	);
}

/** What a resumed read with dispositions found: a group's sequence, or a drop's run and reason. */
function recvDisposition(sub: track.Subscriber): bigint | [bigint, bigint, string] | string {
	const recv = hooks.tryRecvGroup(sub, true);
	if (recv.kind === "group") {
		recv.group.close();
		return recv.group.start;
	}
	if (recv.kind === "drop") return [recv.start, recv.end, recv.reason];
	return recv.kind;
}

test("a resumed reader reports a drop once and still serves a late group", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const ta = copy(a);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: Duration.millis(60_000) } }));
	ta.write(0n);
	expect(recvDisposition(sub)).toBe(0n);
	// A route failing is no verdict: another route may still deliver the group.
	hooks.loseTrackGroups(ta.producer, 1n, 2n);
	expect(recvDisposition(sub)).toBe("idle");
	hooks.dropTrackGroups(ta.producer, 2n, 4n, { reason: "drop" });
	expect(recvDisposition(sub)).toEqual([2n, 4n, "drop"]);
	expect(recvDisposition(sub)).toBe("idle");
	// Re-created under a run already reported dropped.
	ta.write(3n);
	ta.write(4n);
	expect(recvDisposition(sub)).toBe(4n);
	expect(recvDisposition(sub)).toBe(3n);
	expect(recvDisposition(sub)).toBe("idle");

	sub.close();
	front.consumer.close();
	a.close();
});

// A copy folds its record at where the reader is, so one that only reports drops while the reader
// returns gaps holds a bounded record however long it plays.
test("a route copy's record folds while the reader returns only gaps", () => {
	const copies = new Set<track.Subscriber>();
	const fold = hooks.fold;
	hooks.fold = (sub, at) => {
		copies.add(sub);
		fold(sub, at);
	};
	const front = new Front();
	const a = new BroadcastProducer();
	const ta = copy(a);
	front.serve(a.consume());
	const ordered = front.consumer
		.track("seq")
		.subscribe(withMax({ delay: { max: null } }))
		.ordered();
	defer(() => {
		hooks.fold = fold;
		ordered.close();
		front.consumer.close();
		a.close();
	});
	ta.write(0n);
	expect(ordered.tryNextItem()).toMatchObject({ kind: "group" });
	for (let i = 1n; i <= 1000n; i++) {
		// A drop and a skip apart, so each would be a run of its own in the copy's record.
		hooks.dropTrackGroups(ta.producer, 2n * i - 1n, 2n * i, { reason: "drop" });
		hooks.skipTrackGroups(ta.producer, 2n * i, 2n * i + 1n);
		expect(ordered.tryNextItem()).toMatchObject({ kind: "gap", start: 2n * i - 1n, end: 2n * i });
	}
	expect(copies.size).toBeGreaterThan(0);
	for (const sub of copies) expect(hooks.reportedRuns(sub)).toBeLessThanOrEqual(4);
});

// A range widening delivery can owe a drop the wire left untold. Nothing new landed
// to trigger a scan. Mirrors Rust `an_untold_run_is_reported_again_after_a_rescan`.
for (const routed of [false, true]) {
	test(`an untold run is reported again after a rescan (routed=${routed})`, () => {
		const front = new Front();
		const source = new BroadcastProducer();
		const track = copy(source);
		front.serve(source.consume());
		const sub = routed ? front.consumer.track("seq").subscribe() : track.producer.subscribe();
		defer(() => {
			sub.close();
			front.consumer.close();
			source.close();
		});
		track.write(0n);
		expect(drain(sub)).toEqual([0n]);
		hooks.dropTrackGroups(track.producer, 2n, 4n, { reason: "drop" });
		const drop = { kind: "drop", start: 2n, end: 4n, reason: "drop" } as const;
		expect(hooks.tryDrop(sub)).toEqual(drop);
		hooks.untell(sub, 2n, 4n);
		expect(hooks.tryDrop(sub)).toBeUndefined();
		hooks.rescanDrops(sub);
		expect(hooks.tryDrop(sub)).toEqual(drop);
	});
}

test("a separately polled drop does not deliver its run", () => {
	const front = new Front();
	const source = new BroadcastProducer();
	const track = copy(source);
	front.serve(source.consume());
	const sub = front.consumer.track("seq").subscribe();
	track.write(0n);
	expect(drain(sub)).toEqual([0n]);
	hooks.dropTrackGroups(track.producer, 2n, 4n, { reason: "drop" });
	expect(hooks.tryDrop(sub)).toEqual({ kind: "drop", start: 2n, end: 4n, reason: "drop" });
	expect(hooks.tryDrop(sub)).toBeUndefined();
	track.write(3n);
	expect(drain(sub)).toEqual([3n]);
	expect(hooks.tryDrop(sub)).toBeUndefined();
	expect(drain(sub)).toEqual([]);
	sub.close();
	front.consumer.close();
	source.close();
});

// Before the group it passed for, as a direct reader of the copy reports it, so a publisher still
// waiting to say where delivery starts hears of it first.
test("a resumed reader reports a group its serving copy skipped past the budget", async () => {
	const { clock } = manual();
	const front = new Front();
	const a = new BroadcastProducer();
	const ta = copy(a);
	front.serve(a.consume());
	const budget = withMax({ delay: { max: Duration.millis(1_000) } });
	const sub = hooks.serves(front.consumer.track("seq").subscribe(budget));
	const direct = hooks.serves(ta.producer.subscribe(budget));
	expect(recvDisposition(sub)).toBe("idle");
	ta.write(0n);
	ta.write(1n);
	await clock.advance(Duration.nanos(2_000_000_000));
	for (const reader of [direct, sub]) {
		expect(recvDisposition(reader)).toEqual([0n, 1n, "old"]);
		expect(recvDisposition(reader)).toBe(1n);
		expect(recvDisposition(reader)).toBe("idle");
	}

	direct.close();
	sub.close();
	front.consumer.close();
	a.close();
});

// The boundary group goes out from the replaced copy holding it, whatever the serving copy says
// of it: its drop is no verdict, before or after the budget. Mirrors the Rust
// `a_reader_takes_the_boundary_group_the_serving_copy_dropped`.
test("a drop of the boundary group a replaced copy holds is no verdict", async () => {
	const { clock } = manual();
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: Duration.millis(1_000) } }));
	ta.write(0n);
	expect(recvDisposition(sub)).toBe(0n);
	// Group 1 is the boundary, still arriving on the old route.
	ta.write(1n, 1, false);
	front.serve(b.consume());
	await settle();
	// Only the new route gave group 1 up; the old one holds it.
	hooks.dropTrackGroups(tb.producer, 1n, 2n, { reason: "drop" });
	expect(recvDisposition(sub)).toBe(1n);
	expect(recvDisposition(sub)).toBe("idle");
	tb.write(2n);
	expect(recvDisposition(sub)).toBe(2n);
	await clock.advance(Duration.nanos(1_000_000_000));
	expect(recvDisposition(sub)).toBe("idle");

	sub.close();
	front.consumer.close();
	a.close();
	b.close();
});

// A received stale run the reader held back is unknown again once a new upstream subscription
// supersedes it on the serving copy, so it is not reported.
test("a held-back stale run a new subscription supersedes is not reported", async () => {
	const { clock } = manual();
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: Duration.millis(1_000) } }));
	ta.write(0n);
	expect(recvDisposition(sub)).toBe(0n);
	ta.write(1n, 1, false);
	front.serve(b.consume());
	await settle();
	// The new route's upstream judged the boundary group stale; the old route holds it.
	hooks.dropTrackGroups(tb.producer, 1n, 2n, staleHole(1_000));
	expect(recvDisposition(sub)).toBe(1n);
	expect(recvDisposition(sub)).toBe("idle");
	tb.write(2n);
	expect(recvDisposition(sub)).toBe(2n);
	// The route subscribes anew before the old copy is past the budget.
	hooks.supersedeStale(tb.producer);
	await clock.advance(Duration.nanos(1_000_000_000));
	expect(recvDisposition(sub)).toBe("idle");

	sub.close();
	front.consumer.close();
	a.close();
	b.close();
});

test("a drop a replaced route held back is no verdict on the route serving next", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const c = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	const tc = copy(c);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
	ta.write(0n);
	expect(recvDisposition(sub)).toBe(0n);
	// The switch splits at 2, below which the old route may still deliver 1.
	hooks.receiveTrack(ta.producer);
	ta.write(2n, 1, false);
	front.serve(b.consume());
	await settle();
	expect(recvDisposition(sub)).toBe(2n);
	// No verdict: the copy b replaced may still deliver group 1.
	hooks.dropTrackGroups(tb.producer, 1n, 2n, { reason: "drop" });
	expect(recvDisposition(sub)).toBe("idle");
	front.serve(c.consume());
	await settle();
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
	hooks.abortTrack(tb.producer, new StreamError(StreamCode.SessionClosed));
	await settle();
	expect(recvDisposition(sub)).toBe("idle");
	tc.write(1n);
	expect(recvDisposition(sub)).toBe(1n);

	sub.close();
	front.consumer.close();
	a.close();
	b.close();
	c.close();
});

// Every drop of `[start, end)` that settles `sub`, looked up one at a time as a lowered start walks them.
function settledDrops(sub: track.Subscriber, start: bigint, end: bigint): DropRun[] {
	const settled: DropRun[] = [];
	for (let run = hooks.nextSettledDrop(sub, start, end); run; run = hooks.nextSettledDrop(sub, start, end)) {
		if (run === "pending") break;
		start = run.end;
		settled.push(run);
	}
	return settled;
}

// A lowered start owes a front's reader none of the serving copy's route failures: as the drop poll
// judges them, another route may still deliver those groups. Mirrors the Rust
// `a_lowered_start_owes_no_route_failure`.
test("a lowered start owes no route failure", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const ta = copy(a);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
	ta.write(0n);
	expect(recvDisposition(sub)).toBe(0n);
	hooks.dropTrackGroups(ta.producer, 1n, 2n, { reason: "drop" });
	hooks.loseTrackGroups(ta.producer, 2n, 3n);
	const settled = settledDrops(sub, 1n, 3n).map(({ start, end }) => [start, end]);
	expect(settled).toEqual([[1n, 2n]]);

	sub.close();
	front.consumer.close();
	a.close();
});

test("a drop buffered when the serving route fails leaves the group owed", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const track = front.consumer.track("seq");
	await track.info();
	const sub = track.subscribe({ ranges: [{}] });
	ta.write(0n);
	expect(recvDisposition(sub)).toBe(0n);
	hooks.dropTrackGroups(ta.producer, 1n, 2n, { reason: "drop" });
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.Unroutable));
	expect(recvDisposition(sub)).toBe("idle");
	front.serve(b.consume());
	await settle();
	tb.write(1n);
	expect(recvDisposition(sub)).toBe(1n);
	sub.close();
	front.consumer.close();
	a.close();
	b.close();
});

test("a front serving another front reports the inner serving route's drop", async () => {
	const inner = new Front();
	const outer = new Front();
	const a = new BroadcastProducer();
	const ta = copy(a);
	inner.serve(a.consume());
	outer.serve(inner.consumer);
	const sub = outer.consumer.track("seq").subscribe(withMax({ delay: { max: Duration.millis(60_000) } }));
	ta.write(0n);
	expect(recvDisposition(sub)).toBe(0n);
	hooks.dropTrackGroups(ta.producer, 1n, 3n, { reason: "drop" });
	expect(recvDisposition(sub)).toEqual([1n, 3n, "drop"]);
	expect(recvDisposition(sub)).toBe("idle");
	// Re-created under a run already reported dropped.
	ta.write(2n);
	ta.write(3n);
	expect(recvDisposition(sub)).toBe(3n);
	expect(recvDisposition(sub)).toBe(2n);
	expect(recvDisposition(sub)).toBe("idle");

	sub.close();
	outer.consumer.close();
	inner.consumer.close();
	a.close();
});

for (const [field, first, second] of [
	["priority", { priority: 1 }, { priority: 2 }],
	["compression", { compression: "deflate" }, { compression: "none" }],
	["refresh", { refresh: { ratio: 4 } }, { refresh: { ratio: 4, interval: Duration.secs(1) } }],
] as const) {
	test(`track info keeps one ${field} answer across routes`, async () => {
		const front = new Front();
		const a = new BroadcastProducer();
		const b = new BroadcastProducer();
		defined(a.createTrack("seq", first));
		defined(b.createTrack("seq", second));
		front.serve(a.consume());
		expect(await front.consumer.track("seq").info()).toMatchObject(first);
		front.serve(b.consume());
		await expect(front.consumer.track("seq").info()).rejects.toThrow("changed its properties");
		front.consumer.close();
		a.close();
		b.close();
	});
}

test("a failed group on a route whose replacement was refused ends with the refusal", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = defined(a.createTrack("seq", { priority: 1 }));
	defined(b.createTrack("seq", { priority: 2 }));
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	const stalled = hooks.createEmpty(ta, 0n);
	stalled.writeFrame({ payload: enc.encode("0.0"), timestamp: Timestamp.unscaled(stalled.start) });
	const group = sub.tryRecvGroup();
	if (!group) throw new Error("expected group 0");
	await group.readFrame();
	await sub.info();

	front.serve(b.consume());
	await settle();
	hooks.abortGroup(stalled, new StreamError(StreamCode.SessionClosed));
	await expect(group.readFrame()).rejects.toThrow("changed its properties");

	sub.close();
	front.consumer.close();
	a.close();
	b.close();
});

/** A route offering no FETCH, like a moq-transport session's, through every handle the front clones. */
class Unfetchable extends BroadcastConsumer {
	constructor(shared?: never) {
		super(shared);
		overrideBroadcastWire(this, { fetchGroup: undefined });
	}

	override clone(): Unfetchable {
		return new Unfetchable(this.shareState());
	}

	static of(consumer: BroadcastConsumer): Unfetchable {
		return new Unfetchable((consumer as Unfetchable).shareState());
	}
}

test("a failed group whose replacement cannot fetch ends with the failure, or continues from its copy", async () => {
	for (const held of [false, true]) {
		const front = new Front();
		const a = new BroadcastProducer();
		const b = new BroadcastProducer();
		const ta = copy(a);
		const tb = copy(b);
		front.serve(a.consume());
		// A budget wide enough that the newer group never gives group 0 up first.
		const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
		const stalled = ta.write(0n, 1, false);
		const group = sub.tryRecvGroup();
		if (!group) throw new Error("expected group 0");
		await group.readFrame();

		// Like a moq-transport session: the route offers no FETCH to fill the rest from.
		if (held) tb.write(0n, 2);
		else tb.write(1n);
		front.serve(Unfetchable.of(b.consume()));
		await settle();
		const failure = new StreamError(StreamCode.Cancel);
		hooks.abortGroup(stalled, failure);
		if (held) {
			expect(dec.decode((await group.readFrame())?.payload)).toBe("0.1");
			expect(await group.readFrame()).toBeUndefined();
		} else {
			await expect(group.readFrame()).rejects.toBe(failure);
		}

		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	}
});

test("the first fetch of a track says what the track is for later routes", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	for (const [source, priority] of [
		[a, 1],
		[b, 2],
	] as const) {
		const producer = defined(source.createTrack("seq", { priority }));
		const group = hooks.createEmpty(producer, 0n);
		group.writeFrame({ payload: enc.encode(`${priority}`), timestamp: Timestamp.unscaled(group.start) });
		group.finish();
	}
	front.serve(a.consume());
	(await front.consumer.track("seq").fetchGroup(0n)).close();
	front.serve(b.consume());
	await expect(front.consumer.track("seq").fetchGroup(0n)).rejects.toThrow("changed its properties");

	front.consumer.close();
	a.close();
	b.close();
});

test("aborting a fetch stops it while its route's properties are still being checked", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	defined(a.createTrack("seq"));
	// b serves tracks on demand but never answers, so its properties never arrive.
	void wireOf(b).requested();
	front.serve(a.consume());
	await front.consumer.track("seq").info();
	front.serve(b.consume());
	const abort = new AbortController();
	const fetching = front.consumer.track("seq").fetchGroup(0n, { signal: abort.signal });
	await settle();
	abort.abort(new Error("cancelled"));
	await expect(fetching).rejects.toThrow("cancelled");

	front.consumer.close();
	a.close();
	b.close();
});

test("a fetch asks its route alongside that route's properties", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	// a serves tracks on demand but never answers, so its properties never arrive.
	void wireOf(a).requested();
	const { route, asked } = counted(a);
	front.serve(route);
	const fetching = front.consumer.track("seq").fetchGroup(0n);
	void fetching.catch(() => {});
	await settle();
	expect(asked).toEqual([0n]);

	front.consumer.close();
	a.close();
});

test("a fetch never hands out a group from a route refused for its properties", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	defined(a.createTrack("seq", { priority: 1 }));
	const tb = defined(b.createTrack("seq", { priority: 2 }));
	const group = hooks.createEmpty(tb, 0n);
	group.writeFrame({ payload: enc.encode("b"), timestamp: Timestamp.unscaled(group.start) });
	group.finish();
	front.serve(a.consume());
	await front.consumer.track("seq").info();
	const { route, asked } = counted(b);
	front.serve(route);
	await expect(front.consumer.track("seq").fetchGroup(0n)).rejects.toThrow("changed its properties");
	expect(asked).toEqual([0n]);

	front.consumer.close();
	a.close();
	b.close();
});

test("a refused route is not served again by a later compatible source", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const c = new BroadcastProducer();
	const ta = copy(a);
	defined(b.createTrack("seq", { priority: 2 }));
	const tc = copy(c);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	ta.write(0n);
	expect(drain(sub)).toEqual([0n]);
	front.serve(b.consume());
	await settle();
	front.serve(c.consume());
	await settle();
	tc.write(1n);
	expect(drain(sub)).toEqual([]);

	sub.close();
	front.consumer.close();
	a.close();
	b.close();
	c.close();
});

// A switch caps the replaced copy at the largest group any copy holds, at once: a group the old
// route gets after the switch is the new route's, which is asked from there. Mirrors the Rust
// `a_switch_caps_the_replaced_copy_at_the_largest_group_held`.
for (const ordered of [false, true]) {
	test(`a switch caps the replaced copy at the largest group held (ordered: ${ordered})`, async () => {
		const front = new Front();
		const a = new BroadcastProducer();
		const b = new BroadcastProducer();
		const ta = copy(a);
		const tb = copy(b);
		front.serve(a.consume());
		const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
		const keyOrder = ordered ? sub.ordered() : undefined;
		const take = () => {
			if (!keyOrder) return drain(sub);
			const keys: bigint[] = [];
			for (let group = keyOrder.tryNextGroup(); group; group = keyOrder.tryNextGroup()) keys.push(group.start);
			return keys;
		};
		defer(() => {
			(keyOrder ?? sub).close();
			front.consumer.close();
			a.close();
			b.close();
		});
		ta.write(0n);
		expect(take()).toEqual([0n]);
		// Held, though not yet handed out.
		ta.write(1n);
		front.serve(b.consume());
		await settle();
		expect(tb.producer.subscription.peek()?.ranges?.[0]?.start).toBe(1n);
		// The old route finishes the boundary group and sends nothing newer.
		expect(ta.producer.subscription.peek()?.ranges?.[0]?.end).toBe(1n);
		expect(take()).toEqual([1n]);
		ta.write(2n);
		expect(take()).toEqual([]);
		tb.write(2n);
		expect(take()).toEqual([2n]);
	});
}

// A replaced copy holding a group without its head gives it up under a bounded window, so the switch
// asks the serving route for that group rather than leave it to the copy. Mirrors the Rust
// `a_switch_backfills_a_group_the_replaced_copy_holds_without_its_head`.
test("a switch backfills a group the replaced copy holds without its head", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const ordered = front.consumer
		.track("seq")
		.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 0n, end: 3n }] }))
		.ordered();
	defer(() => {
		ordered.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	expect(ordered.tryNextGroup()).toBeUndefined();
	await settle();
	const tail = hooks.receiveGroup(ta.producer, { start: 0n, offset: 1 });
	tail.writeFrame({ payload: enc.encode("0.1"), timestamp: Timestamp.unscaled(0n) });
	tail.finish();
	for (let key = 1n; key < 4n; key++) ta.write(key);
	for (let key = 0n; key < 4n; key++) tb.write(key);
	front.serve(b.consume());
	await settle();
	const items = [];
	for (let item = await ordered.nextItem(); item; item = await ordered.nextItem()) {
		items.push(item.kind === "group" ? `group ${item.group.start}` : `${item.kind} ${item.start}`);
	}
	expect(items).toEqual(["group 0", "group 1", "group 2", "group 3"]);
});

// An ordered read passes every key below a group it hands out, so a group a replaced copy was left
// to drain and lost is asked of the serving route before one above it goes out. Mirrors the Rust
// `an_ordered_read_asks_for_a_lost_drain_before_passing_it`.
test("an ordered read asks for a group a draining copy loses before passing it", async () => {
	const { clock } = manual();
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const ordered = front.consumer
		.track("seq")
		.subscribe(withMax({ delay: { max: null } }))
		.ordered();
	defer(() => {
		ordered.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	ta.write(0n);
	await settle();
	expect(ordered.tryNextGroup()?.start).toBe(0n);
	ta.write(1n);
	ta.write(2n);
	ta.write(3n);
	front.serve(b.consume());
	await settle();
	// The switch leaves groups 1 and 2 to the replaced copy.
	expect(ordered.tryNextGroup()?.start).toBe(1n);
	// Idle past the cache window, so the next write evicts every group but the new edge.
	clock.jump(Duration.millis(DEFAULT_EXPIRY.asMillis() + 1000));
	ta.write(4n);
	tb.write(2n);
	tb.write(3n);
	await settle();
	const keys: bigint[] = [];
	for (let group = ordered.tryNextGroup(); group; group = ordered.tryNextGroup()) {
		keys.push(group.start);
		group.close();
	}
	expect(keys).toEqual([2n, 3n]);
});

for (const bounded of [false, true]) {
	test(`a fill outlives an open route that drops a group (bounded=${bounded})`, async () => {
		const { clock } = manual();
		const front = new Front();
		const a = new BroadcastProducer();
		const b = new BroadcastProducer();
		const ta = copy(a);
		const tb = copy(b);
		const requests = tb.producer.requests();
		const fills: FillGroups[] = [];
		void (async () => {
			for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill())
				fills.push(fill);
		})();
		defer(() => requests.close());
		hooks.receiveTrack(ta.producer);
		front.serve(a.consume());
		const sub = front.consumer.track("seq").subscribe({ ranges: [{ start: 0n, end: bounded ? 5n : undefined }] });
		defer(() => {
			sub.close();
			front.consumer.close();
			a.close();
			b.close();
		});
		for (const key of [0n, 1n, 4n]) ta.write(key);
		const lease = defined(sub.tryRecvGroup());
		expect(lease.start).toBe(4n);
		defer(() => lease.close());
		expect(drain(sub)).toEqual([1n, 0n]);
		front.serve(b.consume());
		await clock.advance(Duration.ZERO);
		tb.write(4n);
		tb.write(5n);
		await settle();
		expect(drain(sub)).toEqual([5n]);
		hooks.dropTrackGroups(ta.producer, 2n, 3n, { reason: "drop" });
		expect(drain(sub)).toEqual([]);
		hooks.skipTrackGroups(ta.producer, 3n, 4n);
		expect(drain(sub)).toEqual([]);
		const next = sub.recvGroup();
		expect(await isPending(next)).toBe(true);
		await clock.advance(Duration.ZERO);
		expect(await isPending(next)).toBe(true);
		const fill = defined(fills.find((f) => f.start <= 2n && f.end > 2n));
		const answer = defined(fill.accept(2n));
		answer.writeFrame({ payload: enc.encode("2.0"), timestamp: Timestamp.unscaled(2n) });
		answer.finish();
		const group = defined(await next);
		expect(group.start).toBe(2n);
		group.close();
	});
}

// A route can answer the metadata query before it accepts the subscription.
// Only the latter says whether the backfill still owes the missing group.
for (const nested of [false, true]) {
	for (const lands of [false, true]) {
		test(`an ordered read waits for the subscription answer (nested ${nested}, lands ${lands})`, async () => {
			const { clock } = manual();
			const front = new Front();
			const inner = new Front();
			const a = new BroadcastProducer();
			const b = new BroadcastProducer();
			const ta = copy(a);
			const requested = wireOf(b).requested();
			front.serve(a.consume());
			const ordered = front.consumer
				.track("seq")
				.subscribe({ ranges: [{}] })
				.ordered();
			defer(() => {
				ordered.close();
				front.consumer.close();
				inner.consumer.close();
				a.close();
				b.close();
			});
			ta.write(0n);
			await settle();
			expect(ordered.tryNextGroup()?.start).toBe(0n);
			ta.write(1n);
			ta.write(2n);
			clock.jump(Duration.millis(DEFAULT_EXPIRY.asMillis() + 1000));
			ta.write(3n);
			const source = gated(b, INFO);
			if (nested) {
				inner.serve(source);
				front.serve(inner.consumer);
			} else front.serve(source);
			await settle();
			const request = defined(await requested);
			const next = ordered.nextGroup();
			expect(await isPending(next)).toBe(true);
			const tb = copyOf(request.accept(INFO));
			if (lands) tb.write(1n);
			expect((await next)?.start).toBe(lands ? 1n : 3n);
		});
	}

	for (const fail of [false, true])
		test(`an ordered take rechecks the gap after a headless group (nested ${nested}, fail ${fail})`, async () => {
			manual();
			const front = new Front();
			const inner = new Front();
			const a = new BroadcastProducer();
			const b = new BroadcastProducer();
			const ta = copy(a);
			const tb = copy(b);
			hooks.receiveTrack(tb.producer);
			hooks.proveTrack(tb.producer);
			hooks.startTrack(tb.producer, { start: 1n, requested: 1n });
			if (nested) {
				inner.serve(a.consume());
				front.serve(inner.consumer);
			} else front.serve(a.consume());
			const ordered = front.consumer
				.track("seq")
				.subscribe({ ranges: [{}] })
				.ordered();
			defer(() => {
				ordered.close();
				front.consumer.close();
				inner.consumer.close();
				a.close();
				b.close();
			});
			ta.write(0n);
			await settle();
			expect(ordered.tryNextGroup()?.start).toBe(0n);
			const tail = hooks.receiveGroup(ta.producer, { start: 1n, offset: 1 });
			tail.writeFrame({ payload: enc.encode("1.1"), timestamp: Timestamp.unscaled(1n) });
			tail.finish();
			ta.write(3n, 1, !fail);
			front.serve(b.consume());
			await settle();
			if (fail) {
				tb.write(3n);
				hooks.abortTrack(ta.producer, new SessionError(SessionCode.Cancel));
			}
			expect(ordered.tryNextGroup()).toBeUndefined();
			tb.write(1n);
			tb.write(2n);
			await settle();
			for (const key of [1n, 2n, 3n]) expect(ordered.tryNextGroup()?.start).toBe(key);
		});
}

// A group a replaced copy lost, before the switch or after it left that copy the group to drain, is
// waited for on the serving route before an ordered read hands out the group above, as a plain
// ordered cursor on that route waits for it: the backfill asks the route's feed from below where it
// started, which owes the group until it lands or its publisher skips it. Mirrors the Rust
// `an_ordered_read_waits_for_a_lost_group_the_serving_route_answers_late`, whose copies' feeds
// start where their session declares, so the group comes from a fill there.
for (const [before, answer] of [
	[false, "land"],
	[true, "land"],
	[false, "skip"],
] as const) {
	for (const nested of [false, true]) {
		test(`an ordered read waits for a lost group its serving route answers late (before ${before}, ${answer}, nested ${nested})`, async () => {
			const { clock } = manual();
			const front = new Front();
			const inner = new Front();
			const a = new BroadcastProducer();
			const b = new BroadcastProducer();
			const ta = copy(a);
			const tb = copy(b);
			hooks.receiveTrack(ta.producer);
			hooks.receiveTrack(tb.producer);
			// Their wires name every start, so a lost group is waited for however long it takes.
			hooks.proveTrack(ta.producer);
			hooks.proveTrack(tb.producer);
			// Its live feed starts at the resume point, until the backfill's demand asks it from below.
			hooks.startTrack(tb.producer, { start: 3n, requested: 3n });
			tb.write(3n);
			front.serve(a.consume());
			const ordered = front.consumer
				.track("seq")
				.subscribe(withMax({ delay: { max: null } }))
				.ordered();
			defer(() => {
				ordered.close();
				front.consumer.close();
				inner.consumer.close();
				a.close();
				b.close();
			});
			ta.write(0n);
			await settle();
			expect(ordered.tryNextGroup()?.start).toBe(0n);
			ta.write(1n);
			ta.write(2n);
			// Idle past the cache window, so the next write evicts every group but the new edge.
			if (before) clock.jump(Duration.millis(DEFAULT_EXPIRY.asMillis() + 1000));
			ta.write(3n);
			if (nested) {
				inner.serve(b.consume());
				front.serve(inner.consumer);
			} else front.serve(b.consume());
			await settle();
			if (!before) {
				// The switch leaves groups 1 and 2 to the replaced copy, which then loses 2.
				expect(ordered.tryNextGroup()?.start).toBe(1n);
				clock.jump(Duration.millis(DEFAULT_EXPIRY.asMillis() + 1000));
				ta.write(4n);
				await settle();
			}
			expect(ordered.tryNextGroup()).toBeUndefined();
			const lost = before ? [1n, 2n] : [2n];
			for (const key of lost) {
				if (answer === "skip") hooks.skipTrackGroups(tb.producer, key, key + 1n);
				else tb.write(key);
			}
			await settle();
			const keys: bigint[] = [];
			for (let group = ordered.tryNextGroup(); group; group = ordered.tryNextGroup()) {
				keys.push(group.start);
				group.close();
			}
			expect(keys).toEqual(answer === "skip" ? [3n] : [...lost, 3n]);
		});
	}
}

// A group a replaced copy was left to drain, which it lost and got again without its head, is asked
// of the serving route before an ordered read hands out the group above: the copy that offers it
// gives it up. The Rust `an_ordered_read_reads_a_drain_its_copy_got_again_without_its_head` hands
// out the reserved group instead.
test("an ordered read asks for a drain its copy holds without its head", async () => {
	const { clock } = manual();
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const ordered = front.consumer
		.track("seq")
		.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 0n, end: 3n }] }))
		.ordered();
	defer(() => {
		ordered.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	ta.write(0n);
	await settle();
	expect(ordered.tryNextGroup()?.start).toBe(0n);
	ta.write(1n);
	ta.write(2n);
	ta.write(3n);
	front.serve(b.consume());
	await settle();
	// The switch leaves groups 1 and 2 to the replaced copy.
	expect(ordered.tryNextGroup()?.start).toBe(1n);
	// Idle past the cache window, so the next write evicts every group but the new edge.
	clock.jump(Duration.millis(DEFAULT_EXPIRY.asMillis() + 1000));
	ta.write(4n);
	const tail = hooks.receiveGroup(ta.producer, { start: 2n, offset: 1 });
	tail.writeFrame({ payload: enc.encode("2.1"), timestamp: Timestamp.unscaled(2n) });
	tail.finish();
	tb.write(2n);
	tb.write(3n);
	await settle();
	const keys: bigint[] = [];
	for (let group = ordered.tryNextGroup(); group; group = ordered.tryNextGroup()) {
		keys.push(group.start);
		group.close();
	}
	expect(keys).toEqual([2n, 3n]);
});

// A group the switch left to a replaced copy to drain, which that copy's cache then evicts, is asked
// of the serving route after all: what the reader gets never depends on what a copy happens to hold.
// Mirrors the Rust `a_group_a_draining_copy_loses_is_backfilled`.
test("a group a draining copy loses is backfilled", async () => {
	const { clock } = manual();
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: null } }));
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	ta.write(0n);
	await settle();
	expect(drain(sub)).toEqual([0n]);
	ta.write(1n);
	ta.write(2n);
	ta.write(3n);
	front.serve(b.consume());
	await settle();
	// The switch leaves groups 1 and 2 to the replaced copy, so it asks the serving route for
	// neither.
	expect(sub.tryRecvGroup()?.start).toBe(3n);
	// Idle past the cache window, so the next write evicts every group but the new edge.
	clock.jump(Duration.millis(DEFAULT_EXPIRY.asMillis() + 1000));
	ta.write(4n);
	await settle();
	expect(drain(sub)).toEqual([]);
	tb.write(1n);
	tb.write(2n);
	await settle();
	expect(drain(sub)).toEqual([2n, 1n]);
});

// A group the switch left to a replaced copy to drain is asked of the serving route once that copy
// no longer offers it, whether the copy is let go or a read of another of its groups keeps it.
// Mirrors the Rust `a_group_a_draining_copy_gives_up_is_backfilled`.
test("a group a draining copy gives up is backfilled", async () => {
	for (const leased of [false, true]) {
		const { clock, installed } = manual();
		const front = new Front();
		const a = new BroadcastProducer();
		const b = new BroadcastProducer();
		const ta = timedCopy(a);
		const tb = timedCopy(b);
		hooks.receiveTrack(tb.producer);
		front.serve(a.consume());
		const sub = front.consumer.track("seq").subscribe(joining(Duration.secs(1)));
		try {
			ta.write(0n);
			await settle();
			expect(drain(sub)).toEqual([0n]);
			ta.write(1n);
			ta.write(2n);
			tb.write(1n);
			front.serve(b.consume());
			await settle();
			tb.write(3n);
			await settle();
			// The switch leaves group 1 to the replaced copy, which hands out only group 2 for now.
			const serving = sub.tryRecvGroup();
			expect(serving?.start).toBe(3n);
			serving?.close();
			const reading = sub.tryRecvGroup();
			expect(reading?.start).toBe(2n);
			if (!leased) reading?.close();
			// A budget later, the replaced copy no longer offers group 1, while the serving route
			// still does.
			await clock.advance(Duration.millis(1200));
			expect(drain(sub), `leased ${leased}`).toEqual([1n]);
			reading?.close();
		} finally {
			sub.close();
			front.consumer.close();
			a.close();
			b.close();
			installed.close();
		}
	}
});

// Mirrors `a_switch_before_any_group_drops_the_replaced_copy` in rs/moq-net/src/model/resume/test.rs, once
// the new route delivers: the Rust front splices a replacement only then.
test("a switch before any group drops the replaced copy once the new route delivers", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	// The old route's groups may land late.
	hooks.receiveTrack(ta.producer);
	front.serve(a.consume());
	// A budget long enough that the replaced copy's late group would still be read.
	const subscription = withMax({ delay: { max: Duration.millis(3_600_000) } });
	const sub = front.consumer.track("seq").subscribe(subscription);
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	expect(drain(sub)).toEqual([]);
	front.serve(b.consume());
	await settle();
	// Nothing held nor handed out: nothing to split, so the new route is asked as the reader was.
	expect(tb.producer.subscription.peek()?.ranges).toEqual(subscription.ranges);
	expect(ta.producer.subscription.peek()).toBeDefined();
	tb.write(2n);
	expect(sub.tryRecvGroup()?.start).toBe(2n);
	// Landing after the new route delivered, the old route's group is not read: the Rust
	// reader never held that copy past the splice.
	ta.write(1n);
	expect(drain(sub)).toEqual([]);
	await settle();
	expect(ta.producer.subscription.peek()).toBeUndefined();
});

// A switch keeps only the incumbent's copy: one whose route was replaced before it delivered goes
// at once, as the Rust front never splices it.
test("a switch before any group drops a replaced copy that never delivered", async () => {
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer(), new BroadcastProducer()];
	const [ta, tb, tc] = sources.map(copy);
	front.serve(sources[0].consume());
	const sub = front.consumer.track("seq").subscribe();
	defer(() => {
		sub.close();
		front.consumer.close();
		for (const source of sources) source.close();
	});
	front.serve(sources[1].consume());
	await settle();
	expect(tb.producer.subscription.peek()).toBeDefined();
	front.serve(sources[2].consume());
	await settle();
	expect(tb.producer.subscription.peek()).toBeUndefined();
	// The incumbent still serves until the new route delivers.
	ta.write(0n);
	await settle();
	expect(drain(sub)).toEqual([0n]);
	tc.write(1n);
	expect(drain(sub)).toEqual([1n]);
});

// Parking between routes replaces the serving route with none: the copy that served stays until the
// next route delivers, as the Rust front keeps reading it until the replacement splices.
test("a switch before any group after a park keeps the parked copy until the new route delivers", async () => {
	const front = new Front();
	const sources = [new BroadcastProducer(), new BroadcastProducer()];
	const [ta, tb] = sources.map(copy);
	front.serve(sources[0].consume());
	const sub = front.consumer.track("seq").subscribe();
	defer(() => {
		sub.close();
		front.consumer.close();
		for (const source of sources) source.close();
	});
	await settle();
	front.park();
	front.serve(sources[1].consume());
	await settle();
	ta.write(0n);
	await settle();
	expect(drain(sub)).toEqual([0n]);
	tb.write(1n);
	expect(drain(sub)).toEqual([1n]);
});

test("a group the new route replays bounds nothing, so the old route's next group still arrives", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	ta.write(0n);
	expect(drain(sub)).toEqual([0n]);
	ta.write(1n);
	front.serve(b.consume());
	await settle();
	// The new route only replays group 0, which was already handed out.
	tb.write(0n);
	expect(drain(sub)).toEqual([1n]);

	sub.close();
	front.consumer.close();
	a.close();
	b.close();
});

test.each([true, false])(
	"a group every route holds comes from the serving one, so replaced copies go (ordered: %s)",
	async (ordered) => {
		const front = new Front();
		const sources = Array.from({ length: 4 }, () => new BroadcastProducer());
		const copies = sources.map(copy);
		front.serve(sources[0].consume());
		const sub = front.consumer.track("seq").subscribe();
		const view = ordered ? sub.ordered() : undefined;
		const next = async () => {
			const group = await (view ? view.nextGroup() : sub.recvGroup());
			group?.close();
			return group?.start;
		};
		copies[0].write(0n);
		expect(await next()).toBe(0n);
		let pending = next();
		for (let route = 1; route < sources.length; route++) {
			front.serve(sources[route].consume());
			await settle();
			// Every route so far holds the next group.
			for (const held of copies.slice(0, route + 1)) held.write(BigInt(route));
			expect(await pending).toBe(BigInt(route));
			// The serving copy's group bounded the previous route's copy, so the next read lets it go.
			pending = next();
			await settle();
			expect(copies[route - 1].producer.demand().wanted.peek()).toBe(false);
		}

		view?.close();
		sub.close();
		front.consumer.close();
		for (const source of sources) source.close();
	},
);

test.each([
	[true, true],
	[false, true],
	[true, false],
	[false, false],
])(
	"a group the serving copy failed continues from a replaced copy that holds it (ordered: %p, failed before handout: %p)",
	async (ordered, early) => {
		const front = new Front();
		const a = new BroadcastProducer();
		const b = new BroadcastProducer();
		const ta = copy(a);
		const tb = copy(b);
		front.serve(a.consume());
		const sub = front.consumer.track("seq").subscribe();
		const view = ordered ? sub.ordered() : undefined;
		const next = () => (view ? view.nextGroup() : sub.recvGroup());
		ta.write(0n);
		(await next())?.close();
		front.serve(b.consume());
		await settle();

		// Both routes hold group 1: the old one whole, the serving one failing after a frame.
		ta.write(1n, 2);
		const failing = tb.write(1n, 1, false);
		const fail = () => hooks.abortGroup(failing, new StreamError(StreamCode.SessionClosed));
		if (early) fail();
		const group = await next();
		if (group?.start !== 1n) throw new Error("expected group 1");
		// Reading on must not let go of the replaced copy while the group still needs it.
		const later = next();
		await settle();
		if (!early) fail();
		expect(dec.decode((await group.readFrame())?.payload)).toBe("1.0");
		expect(dec.decode((await group.readFrame())?.payload)).toBe("1.1");
		expect(await group.readFrame()).toBeUndefined();

		group.close();
		tb.write(2n);
		expect((await later)?.start).toBe(2n);
		view?.close();
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	},
);

test.each([true, false])(
	"a replaced copy whose route fails still backs a group handed out while it held it (ordered: %p)",
	async (ordered) => {
		const front = new Front();
		const a = new BroadcastProducer();
		const b = new BroadcastProducer();
		const ta = copy(a);
		const tb = copy(b);
		front.serve(a.consume());
		const sub = front.consumer.track("seq").subscribe();
		const view = ordered ? sub.ordered() : undefined;
		const next = () => (view ? view.nextGroup() : sub.recvGroup());
		ta.write(0n);
		(await next())?.close();
		front.serve(b.consume());
		await settle();

		ta.write(1n, 2);
		const failing = tb.write(1n, 1, false);
		const group = await next();
		if (group?.start !== 1n) throw new Error("expected group 1");
		expect(dec.decode((await group.readFrame())?.payload)).toBe("1.0");

		// The old route goes away, and the reader reads on and sees its copy end.
		hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
		const later = next();
		await settle();
		hooks.abortGroup(failing, new StreamError(StreamCode.SessionClosed));
		expect(dec.decode((await group.readFrame())?.payload)).toBe("1.1");
		expect(await group.readFrame()).toBeUndefined();

		group.close();
		tb.write(2n);
		expect((await later)?.start).toBe(2n);
		view?.close();
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	},
);

test("a fetched group that fails on the route still serving waits for the next route", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	// WireRoute a's request handler holds the refetch of its failed group open, as Rust's tests do
	// with `requests()`: without one, a miss there is NotFound at once.
	const pending = ta.producer.requests();
	const failing = ta.write(5n, 1, false);
	front.serve(a.consume());
	const group = await front.consumer.track("seq").fetchGroup(5n);
	expect(dec.decode((await group.readFrame())?.payload)).toBe("5.0");

	// Its route stays current, so its only copy of group 5 is the failed one.
	hooks.abortGroup(failing, new StreamError(StreamCode.SessionClosed));
	const read = group.readFrame();
	// Timers still run: recovery does not spin on the failed copy.
	await settle();
	await settle();

	tb.write(5n, 2);
	front.serve(b.consume());
	expect(dec.decode((await read)?.payload)).toBe("5.1");
	expect(await group.readFrame()).toBeUndefined();

	pending.close();
	front.consumer.close();
	a.close();
	b.close();
});

test("a group failed before handout starts on the next route", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	// WireRoute a's request handler holds the refetch of its failed group open until the next route.
	const pending = ta.producer.requests();
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	// The old route fails group 0 before the reader takes it.
	const failed = ta.write(0n, 1, false);
	hooks.abortGroup(failed, new StreamError(StreamCode.SessionClosed));
	expect(sub.tryRecvGroup()).toBeUndefined();
	const pendingGroup = sub.recvGroup();
	tb.write(0n, 2);
	front.serve(b.consume());
	const group = defined(await pendingGroup);
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.1");

	pending.close();
	sub.close();
	front.consumer.close();
	a.close();
	b.close();
});

test("track info asks the next route when the current one never answers", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	// a serves tracks on demand but never answers.
	void wireOf(a).requested();
	defined(b.createTrack("seq", { priority: 2 }));
	front.serve(a.consume());
	const info = front.consumer.track("seq").info();
	await settle();
	front.serve(b.consume());
	expect((await info).priority).toBe(2);

	front.consumer.close();
	a.close();
	b.close();
});

test("a route superseded while its properties are checked stops being asked", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const c = new BroadcastProducer();
	copy(a);
	copy(c);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	await sub.info();
	// b never answers what the track is, so its splice waits on it.
	const pulled = wireOf(b).requested();
	front.serve(b.consume());
	await settle();
	const request = await pulled;
	if (!request) throw new Error("b was never asked");

	front.serve(c.consume());
	await settle();
	// Nobody asks b any more, so its late answer is let go.
	const late = request.accept();
	await settle();
	expect(late.closed.peek()).toBeDefined();

	sub.close();
	front.consumer.close();
	a.close();
	b.close();
	c.close();
});

test("track info waits for the copy being read to say what the track is", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	// a answers what the track is only when told to.
	const requests = wireOf(a).requested();
	defined(b.createTrack("seq", { priority: 2 }));
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	front.serve(b.consume());
	const info = front.consumer.track("seq").info();
	info.catch(() => {});
	await settle();

	const request = await requests;
	request?.accept({ priority: 1 });
	await expect(info).rejects.toThrow("changed its properties");
	expect((await sub.info()).priority).toBe(1);

	sub.close();
	front.consumer.close();
	a.close();
	b.close();
});

test("a serving track verdict keeps its cause after delivering", async () => {
	const front = new Front();
	const source = new BroadcastProducer();
	const track = copy(source);
	front.serve(source.consume());
	const sub = front.consumer.track("seq").subscribe();
	defer(() => {
		sub.close();
		front.consumer.close();
		source.close();
	});
	track.write(0n);
	const first = await sub.recvGroup();
	expect(first?.start).toBe(0n);
	first?.close();
	const cause = new StreamError(StreamCode.FrameTooLarge);
	hooks.abortTrack(track.producer, cause);
	await expect(sub.recvGroup()).rejects.toBe(cause);
});

test("a refusal from the copy being read is the track's answer, for its readers and fetches alike", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	// a refuses the track only when told to.
	const requests = wireOf(a).requested();
	const tb = copy(b);
	tb.write(0n);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	front.serve(b.consume());
	const fetching = front.consumer.track("seq").fetchGroup(0n);
	fetching.catch(() => {});
	await settle();

	const request = await requests;
	request?.reject(new NotFound("seq"));
	await expect(fetching).rejects.toBeInstanceOf(NotFound);
	await expect(sub.recvGroup()).rejects.toBeInstanceOf(NotFound);

	sub.close();
	front.consumer.close();
	a.close();
	b.close();
});

test("a fetch waits for the copy being read to say what the track is", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	// a answers what the track is only when told to.
	const requests = wireOf(a).requested();
	const tb = defined(b.createTrack("seq", { priority: 2 }));
	const group = hooks.createEmpty(tb, 0n);
	group.writeFrame({ payload: enc.encode("b"), timestamp: Timestamp.unscaled(group.start) });
	group.finish();
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	front.serve(b.consume());
	const fetching = front.consumer.track("seq").fetchGroup(0n);
	fetching.catch(() => {});
	await settle();

	const request = await requests;
	request?.accept({ priority: 1 });
	await expect(fetching).rejects.toThrow("changed its properties");

	sub.close();
	front.consumer.close();
	a.close();
	b.close();
});

// Groups buffered on a copy a switch replaced are delivered after it, however long the reader pauses
// and whether or not the serving copy ran out meanwhile. Mirrors the Rust
// `a_replaced_copys_buffered_groups_outlive_the_budget`.
test("a replaced copy's buffered groups outlive the budget", async () => {
	const cases = [false, true].flatMap((ends) => [
		{ ends, held: [1n] },
		{ ends, held: [1n, 2n, 3n] },
	]);
	for (const { ends, held } of cases) {
		const { clock, installed } = manual();
		try {
			const front = new Front();
			const a = new BroadcastProducer();
			const b = new BroadcastProducer();
			const ta = copy(a);
			const tb = copy(b);
			front.serve(a.consume());
			const sub = front.consumer.track("seq").subscribe();
			ta.write(0n);
			expect(drain(sub)).toEqual([0n]);
			for (const key of held) ta.write(key);
			front.serve(b.consume());
			await settle();
			tb.write(4n);
			if (ends) {
				tb.producer.finish();
				tb.producer.close();
			}
			await clock.advance(Duration.secs(3));
			expect(drain(sub)).toEqual([4n, ...held.toReversed()]);
			sub.close();
			front.consumer.close();
			a.close();
			b.close();
		} finally {
			installed.close();
		}
	}
});

// A replaced copy holds a paused reader's last group for as long as the publisher keeps it, and is then
// let go though the group was never read. Mirrors the Rust
// `a_replaced_copys_last_group_is_let_go_past_the_max_age`.
test("a replaced copy's last group is let go past the max age", async () => {
	const { clock, installed } = manual();
	try {
		const front = new Front();
		const a = new BroadcastProducer();
		const b = new BroadcastProducer();
		const made = (source: BroadcastProducer) =>
			copyOf(defined(source.createTrack("seq", { maxAge: Duration.secs(2) })));
		const ta = made(a);
		const tb = made(b);
		front.serve(a.consume());
		const sub = front.consumer.track("seq").subscribe();
		ta.write(0n);
		expect(drain(sub)).toEqual([0n]);
		ta.write(1n);
		front.serve(b.consume());
		await settle();
		tb.write(4n);
		await clock.advance(Duration.secs(1));
		hooks.nextSettledDrop(sub, 1n, 5n);
		await settle();
		expect(ta.producer.demand().wanted.peek()).toBe(true);
		await clock.advance(Duration.secs(2));
		hooks.nextSettledDrop(sub, 1n, 5n);
		await settle();
		expect(ta.producer.demand().wanted.peek()).toBe(false);
		expect(drain(sub)).toEqual([4n]);
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	} finally {
		installed.close();
	}
});

// An unread group the reader's own cap keeps out holds a replaced copy for a budget alone, however long
// the budget keeps groups that can be read. Mirrors the Rust
// `a_clean_drain_ends_the_wait_for_a_replaced_copys_unread_group_after_a_budget`.
test("a replaced copy's unread group past the local cap holds it for a budget", async () => {
	const { clock, installed } = manual();
	try {
		const front = new Front();
		const a = new BroadcastProducer();
		const b = new BroadcastProducer();
		const ta = copy(a);
		const tb = copy(b);
		front.serve(a.consume());
		const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: Duration.secs(1) } }));
		ta.write(0n);
		expect(drain(sub)).toEqual([0n]);
		ta.write(1n);
		sub.withRange({ end: { excluded: 1n } });
		front.serve(b.consume());
		await settle();
		tb.producer.finish();
		tb.producer.close();
		await settle();
		hooks.nextSettledDrop(sub, 0n, 5n);
		await settle();
		expect(ta.producer.demand().wanted.peek()).toBe(true);
		await clock.advance(Duration.secs(2));
		hooks.nextSettledDrop(sub, 0n, 5n);
		await settle();
		expect(ta.producer.demand().wanted.peek()).toBe(false);
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	} finally {
		installed.close();
	}
});

// Late groups a replaced copy holds unread, fresh by their own successors there, outlive the
// serving copy's old arrival above them making the gap below it stale, as they do on one track: a
// cursor never forgets what it still holds to hand out. Mirrors the Rust
// `a_replaced_copys_unread_late_groups_outlive_the_serving_copys_stale_verdict`.
test("a replaced copy's unread late groups outlive the serving copy's stale verdict", async () => {
	for (const mode of ["direct", "routed", "expire"]) {
		const routed = mode !== "direct";
		const { clock, installed } = manual();
		try {
			const front = new Front();
			const a = new BroadcastProducer();
			const b = new BroadcastProducer();
			const ta = copy(a);
			const tb = copy(b);
			front.serve(a.consume());
			const budget = withMax({ delay: { max: Duration.millis(1_000) } });
			// A session, which still sheds by the budget.
			const sub = hooks.serves(
				routed ? front.consumer.track("seq").subscribe(budget) : ta.producer.subscribe(budget),
			);
			ta.write(0n);
			ta.write(5n);
			// Held, so the replaced copy stays subscribed.
			const held = defined(sub.tryRecvGroup());
			expect(held.start).toBe(5n);
			expect(drain(sub)).toEqual([0n]);
			if (routed) {
				front.serve(b.consume());
				await settle();
			}
			expect(drain(sub)).toEqual([]);
			// 6 arrives long before the late groups, and the reader looks only once they land: 4 is
			// stale by 5, while 2 and 1 are fresh by 4 and 2.
			(routed ? tb : ta).write(6n);
			await clock.advance(Duration.millis(2_000));
			for (const key of [4n, 2n, 1n]) ta.write(key);
			held.close();
			hooks.nextSettledDrop(sub, 1n, 5n);
			if (mode === "expire") {
				// Without a group read, retention ends when the local successors age out.
				await clock.advance(Duration.secs(1));
				hooks.nextSettledDrop(sub, 1n, 5n);
				await settle();
				expect(ta.producer.demand().wanted.peek()).toBe(false);
				expect(drain(sub)).toEqual([6n]);
			} else {
				expect(drain(sub), mode).toEqual([6n, 2n, 1n]);
			}
			sub.close();
			front.consumer.close();
			a.close();
			b.close();
		} finally {
			installed.close();
		}
	}
});

for (const nested of [false, true]) {
	test(`a widening reopens a skip after the route leaves (nested=${nested})`, async () => {
		const { clock } = manual();
		const front = new Front();
		const inner = new Front();
		const a = new BroadcastProducer();
		const b = new BroadcastProducer();
		const ta = copy(a);
		const tb = copy(b);
		if (nested) {
			inner.serve(a.consume());
			front.serve(inner.consumer);
		} else front.serve(a.consume());
		const sub = hooks.serves(front.consumer.track("seq").subscribe(withMax({ delay: { max: SECOND } })));
		defer(() => {
			sub.close();
			front.consumer.close();
			inner.consumer.close();
			a.close();
			b.close();
		});
		ta.write(0n);
		expect(drain(sub)).toEqual([0n]);
		ta.write(1n);
		ta.write(2n);
		await clock.advance(Duration.millis(1500));
		ta.write(3n);
		expect(drain(sub)).toEqual([3n, 2n]);
		front.serve(b.consume());
		await settle();
		tb.write(4n);
		expect(drain(sub)).toEqual([4n]);
		a.close();
		await clock.advance(Duration.millis(1500));
		tb.write(5n);
		expect(drain(sub)).toEqual([5n]);
		sub.update(withMax({ delay: { max: null } }));
		expect(drain(sub)).toEqual([]);
		tb.write(1n);
		await settle();
		expect(drain(sub)).toEqual([1n]);
	});
}

// A front folds past groups its upstream gave up as stale, on the copy still serving or one it
// replaced, and asks for them again once the reader widens past the budget that gave them up. Mirrors
// the Rust `a_front_asks_again_for_a_stale_group_it_folded_past`.
for (const [nested, switched] of [
	[false, false],
	[false, true],
	[true, false],
]) {
	for (const [max, reopens] of [
		[null, true],
		[Duration.secs(20), true],
		[Duration.secs(5), false],
		[Duration.secs(1), false],
	] as const) {
		test(`a front asks again for stale groups it folded past (nested=${nested}, switched=${switched}, max=${max?.asMillis()})`, async () => {
			manual();
			const front = new Front();
			const inner = new Front();
			const a = new BroadcastProducer();
			const b = new BroadcastProducer();
			const [ta, tb] = [timedCopy(a), timedCopy(b)];
			for (const { producer } of [ta, tb]) hooks.receiveTrack(producer);
			const requests = [ta.producer.requests(), tb.producer.requests()];
			const serving = nested ? inner : front;
			if (nested) front.serve(inner.consumer);
			serving.serve(a.consume());
			const sub = hooks.serves(front.consumer.track("seq").subscribe(joining(Duration.secs(5))));
			defer(() => {
				sub.close();
				for (const handler of requests) handler.close();
				front.consumer.close();
				inner.consumer.close();
				a.close();
				b.close();
			});
			const asks: [bigint, bigint][] = [];
			for (const handler of requests)
				void (async () => {
					for (let fill = await handler.requestedFill(); fill; fill = await handler.requestedFill())
						asks.push([fill.start, fill.end]);
				})();
			const asked = (key: bigint) => asks.some(([start, end]) => start <= key && key < end);
			ta.write(0n);
			expect(drain(sub)).toEqual([0n]);
			hooks.dropTrackGroups(ta.producer, 1n, 2n, staleHole(5000));
			ta.write(2n);
			ta.write(7n);
			expect(drain(sub).sort()).toEqual([2n, 7n]);
			if (switched) {
				hooks.dropTrackGroups(tb.producer, 1n, 2n, staleHole(5000));
				serving.serve(b.consume());
				await settle();
			}
			// Past the budget of both, so handing them out folds what lies below 2.
			for (const key of [14n, 20n]) {
				(switched ? tb : ta).write(key);
				expect(drain(sub)).toEqual([key]);
			}
			await settle();
			expect(hooks.handedOut(sub, 1n)).toBe(true);
			expect(asked(1n)).toBe(false);
			sub.update(joining(max));
			expect(drain(sub)).toEqual([]);
			await settle();
			expect(hooks.handedOut(sub, 1n)).toBe(!reopens);
			expect(asked(1n)).toBe(reopens);
			if (!reopens) return;
			// Narrowed again before that fill answers, the reader folds it again, and still owes it to
			// the next widening.
			sub.update(joining(Duration.secs(5)));
			for (const key of [28n, 34n]) {
				(switched ? tb : ta).write(key);
				expect(drain(sub)).toEqual([key]);
			}
			await settle();
			expect(hooks.handedOut(sub, 1n)).toBe(true);
			sub.update(joining(null));
			expect(drain(sub)).toEqual([]);
			expect(hooks.handedOut(sub, 1n)).toBe(false);
		});
	}
}

for (const nested of [false, true]) {
	for (const returned of [false, true]) {
		test(`a widened front ordered reader asks stale give-ups again (nested=${nested}, returned=${returned})`, async () => {
			const { clock } = manual();
			const front = new Front();
			const inner = new Front();
			const a = new BroadcastProducer();
			const ta = copy(a);
			hooks.receiveTrack(ta.producer);
			const requestsA = ta.producer.requests();
			if (nested) {
				inner.serve(a.consume());
				front.serve(inner.consumer);
			} else front.serve(a.consume());
			const ordered = front.consumer
				.track("seq")
				.subscribe(withMax({ delay: { max: SECOND } }))
				.ordered();
			const readItems = () => {
				const out: string[] = [];
				for (let item = ordered.tryNextItem(); item; item = ordered.tryNextItem()) {
					out.push(
						item.kind === "gap"
							? `gap ${item.start}..${item.end} (${toStreamCode(item.error)})`
							: `group ${item.group.start}`,
					);
				}
				return out;
			};
			defer(() => {
				requestsA.close();
				ordered.close();
				front.consumer.close();
				inner.consumer.close();
				a.close();
			});

			ta.write(0n);
			await clock.advance(Duration.ZERO);
			expect(readItems()).toEqual(["group 0"]);
			if (returned) hooks.skipTrackGroups(ta.producer, 1n, 2n);
			else hooks.loseTrackGroups(ta.producer, 1n, 2n);
			hooks.dropTrackGroups(ta.producer, 2n, 3n, staleHole(1_000));
			ta.write(3n);
			await clock.advance(Duration.ZERO);

			if (returned) {
				expect(readItems()).toEqual([`gap 2..3 (${StreamCode.Old})`, "group 3"]);
			} else {
				expect(readItems()).toEqual([]);
				const fill = defined(await requestsA.requestedFill());
				expect([fill.start, fill.end]).toEqual([1n, 2n]);
				expect(await isPending(requestsA.requestedFill())).toBe(true);
			}

			ordered.update(withMax({ delay: { max: Duration.secs(3600) } }));
			if (returned) {
				const b = new BroadcastProducer();
				const tb = copy(b);
				hooks.receiveTrack(tb.producer);
				const requestsB = tb.producer.requests();
				defer(() => {
					requestsB.close();
					b.close();
				});
				if (nested) inner.serve(b.consume());
				else front.serve(b.consume());
				await clock.advance(Duration.ZERO);
				expect(readItems()).toEqual([]);
				expect(await isPending(requestsA.requestedFill())).toBe(true);
				expect(await isPending(requestsB.requestedFill())).toBe(true);
				tb.write(2n);
				tb.write(4n);
				await clock.advance(Duration.ZERO);
				expect(readItems()).toEqual(["group 4"]);
			} else {
				hooks.skipTrackGroups(ta.producer, 1n, 2n);
				await clock.advance(Duration.ZERO);
				expect(readItems()).toEqual([]);
				const fill = defined(await requestsA.requestedFill());
				expect([fill.start, fill.end]).toEqual([2n, 3n]);
				ta.write(2n);
				await clock.advance(Duration.ZERO);
				expect(readItems()).toEqual(["group 2", "group 3"]);
			}
		});
	}
}

for (const nested of [false, true]) {
	test(`a widened front ordered reader asks its copy's aged fill again (nested=${nested})`, async () => {
		const { clock } = manual();
		const front = new Front();
		const inner = new Front();
		const a = new BroadcastProducer();
		const ta = copy(a);
		hooks.receiveTrack(ta.producer);
		const requestsA = ta.producer.requests();
		if (nested) {
			inner.serve(a.consume());
			front.serve(inner.consumer);
		} else front.serve(a.consume());
		const terms = (max: Duration): track.Subscription => ({
			ranges: [{ end: 1n }, { start: { live: { min: null, max } } }],
		});
		const ordered = front.consumer.track("seq").subscribe(terms(SECOND)).ordered();
		const readItems = () => {
			const out: string[] = [];
			for (let item = ordered.tryNextItem(); item; item = ordered.tryNextItem()) {
				out.push(
					item.kind === "gap"
						? `gap ${item.start}..${item.end} (${toStreamCode(item.error)})`
						: `group ${item.group.start}`,
				);
			}
			return out;
		};
		defer(() => {
			requestsA.close();
			ordered.close();
			front.consumer.close();
			inner.consumer.close();
			a.close();
		});

		const fills: track.FillGroups[] = [];
		void (async () => {
			for (let fill = await requestsA.requestedFill(); fill; fill = await requestsA.requestedFill()) {
				fills.push(fill);
			}
		})();

		ta.write(0n);
		await clock.advance(Duration.ZERO);
		expect(readItems()).toEqual(["group 0"]);
		hooks.loseTrackGroups(ta.producer, 1n, 3n);
		ta.write(3n);
		await clock.advance(Duration.ZERO);
		expect(readItems()).toEqual([]);
		await settle();
		expect(fills.length).toBeGreaterThan(0);
		fills.length = 0;

		// Age out 2..3 past the live join's narrow budget while 1..2 stays owed by history 0..2.
		await clock.advance(Duration.millis(1500));
		expect(readItems()).toEqual([]);

		ordered.update(terms(Duration.secs(3600)));
		hooks.skipTrackGroups(ta.producer, 1n, 2n);
		await clock.advance(Duration.ZERO);
		expect(readItems()).toEqual([]);
		await settle();
		expect(fills.some((fill) => fill.start <= 2n && (fill.end === undefined || fill.end >= 3n))).toBe(true);
		ta.write(2n);
		await clock.advance(Duration.ZERO);
		expect(readItems()).toEqual(["group 2", "group 3"]);
	});
}

test("a front's ordered read reports an OLD verdict its copy's maxAge bound decided", async () => {
	const { clock } = manual();
	const front = new Front();
	const a = new BroadcastProducer();
	const producer = defined(a.createTrack("seq", { timescale: Timescale.MILLI, maxAge: Duration.secs(2) }));
	hooks.receiveTrack(producer);
	front.serve(a.consume());
	const ordered = front.consumer
		.track("seq")
		.subscribe(withMax({ delay: { max: Duration.secs(5) } }))
		.ordered();
	const readItems = () => {
		const out: string[] = [];
		for (let item = ordered.tryNextItem(); item; item = ordered.tryNextItem()) {
			out.push(
				item.kind === "gap"
					? `gap ${item.start}..${item.end} (${toStreamCode(item.error)})`
					: `group ${item.group.start}`,
			);
		}
		return out;
	};
	defer(() => {
		ordered.close();
		front.consumer.close();
		a.close();
	});

	const g0 = hooks.createEmpty(producer, 0n);
	g0.writeFrame(textFrame("0", Timestamp.fromMillis(0)));
	g0.finish();
	await clock.advance(Duration.ZERO);
	expect(readItems()).toEqual(["group 0"]);

	hooks.dropTrackGroups(producer, 1n, 3000n, staleHole(2_000));
	const g3000 = hooks.createEmpty(producer, 3000n);
	g3000.writeFrame(textFrame("3000", Timestamp.fromMillis(3000)));
	g3000.finish();
	await clock.advance(Duration.ZERO);
	expect(readItems()).toEqual([`gap 1..3000 (${StreamCode.Old})`, "group 3000"]);
});

for (const nested of [false, true]) {
	test(`a returned gap advances the ordered floor across a switch before any higher group arrives (nested=${nested})`, async () => {
		const { clock } = manual();
		const front = new Front();
		const inner = new Front();
		const a = new BroadcastProducer();
		const b = new BroadcastProducer();
		const ta = copy(a);
		hooks.receiveTrack(ta.producer);
		const tb = copy(b);
		hooks.receiveTrack(tb.producer);
		const requestsB = tb.producer.requests();
		const fillsB: FillGroups[] = [];
		const drainB = (async () => {
			for (;;) {
				const fill = await requestsB.requestedFill();
				if (!fill) break;
				fillsB.push(fill);
			}
		})();
		if (nested) {
			inner.serve(a.consume());
			front.serve(inner.consumer);
		} else {
			front.serve(a.consume());
		}
		const ordered = front.consumer
			.track("seq")
			.subscribe(withMax({ delay: { max: Duration.secs(1) } }))
			.ordered();
		const readItems = () => {
			const out: string[] = [];
			for (let item = ordered.tryNextItem(); item; item = ordered.tryNextItem()) {
				out.push(
					item.kind === "gap"
						? `gap ${item.start}..${item.end} (${toStreamCode(item.error)})`
						: `group ${item.group.start}`,
				);
			}
			return out;
		};
		defer(() => {
			requestsB.close();
			ordered.close();
			front.consumer.close();
			inner.consumer.close();
			a.close();
			b.close();
			void drainB;
		});

		ta.write(0n);
		await clock.advance(Duration.ZERO);
		expect(readItems()).toEqual(["group 0"]);

		// Return OLD gap 1..2 BEFORE any higher group arrives (so #newest remains 0n).
		hooks.dropTrackGroups(ta.producer, 1n, 2n, staleHole(1_000));
		await clock.advance(Duration.ZERO);
		expect(readItems()).toEqual([`gap 1..2 (${StreamCode.Old})`]);

		// Widen and switch to a received copy that lost 1 and holds 2: 1 must NOT be asked again
		// and group 2 must be delivered immediately without blocking on a fill for 1.
		ordered.update(withMax({ delay: { max: Duration.secs(3600) } }));
		hooks.loseTrackGroups(tb.producer, 1n, 2n);
		tb.write(2n);
		if (nested) inner.serve(b.consume());
		else front.serve(b.consume());
		await settle();
		expect(readItems()).toEqual(["group 2"]);
		expect(fillsB.length).toBe(0);
	});
}

test("a widened front rejudge preserves an unreturned final gap", async () => {
	const { clock } = manual();
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	hooks.receiveTrack(ta.producer);
	const tb = copy(b);
	hooks.receiveTrack(tb.producer);
	front.serve(a.consume());
	const ordered = front.consumer
		.track("seq")
		.subscribe(withMax({ delay: { max: Duration.secs(1) } }))
		.ordered();
	const readItems = () => {
		const out: string[] = [];
		for (let item = ordered.tryNextItem(); item; item = ordered.tryNextItem()) {
			out.push(
				item.kind === "gap"
					? `gap ${item.start}..${item.end} (${toStreamCode(item.error)})`
					: `group ${item.group.start}`,
			);
		}
		return out;
	};
	defer(() => {
		ordered.close();
		front.consumer.close();
		a.close();
		b.close();
	});

	ta.write(0n);
	await clock.advance(Duration.ZERO);
	expect(readItems()).toEqual(["group 0"]);

	// Final drop 2..3 waits in ordered gaps behind owed 1..2.
	hooks.dropTrackGroups(ta.producer, 2n, 3n, { reason: "drop" });
	await clock.advance(Duration.ZERO);
	expect(readItems()).toEqual([]);

	// Switch to B giving up 2..4 as stale(1s) while A still feeds 1..2.
	front.serve(b.consume());
	hooks.dropTrackGroups(tb.producer, 2n, 4n, staleHole(1_000));
	await clock.advance(Duration.ZERO);
	expect(readItems()).toEqual([]);

	// Widen: 3..4 reopens, while final 2..3 must still be returned.
	ordered.update(withMax({ delay: { max: Duration.secs(3600) } }));
	await clock.advance(Duration.ZERO);
	hooks.skipTrackGroups(ta.producer, 1n, 2n);
	hooks.skipTrackGroups(tb.producer, 1n, 2n);
	tb.write(3n);
	tb.write(4n);
	await clock.advance(Duration.ZERO);
	expect(readItems()).toEqual([`gap 2..3 (${StreamCode.NotFound})`, "group 3", "group 4"]);
});

test("a pending history start protects the group that can still contain its time", async () => {
	const { clock } = manual();
	const front = new Front();
	const source = new BroadcastProducer();
	const copyTrack = timedCopy(source);
	hooks.receiveTrack(copyTrack.producer);
	front.serve(source.consume());
	const ordered = front.consumer
		.track("seq")
		.subscribe({
			ranges: [{ start: { live: { min: null, max: Duration.secs(1) } } }, { start: 6700n }],
		})
		.ordered();
	defer(() => {
		ordered.close();
		front.consumer.close();
		source.close();
	});

	copyTrack.write(0n);
	await clock.advance(Duration.ZERO);
	const first = ordered.tryNextItem();
	expect(first?.kind === "group" && first.group.start).toBe(0n);
	hooks.dropTrackGroups(copyTrack.producer, 0n, 6001n, staleHole(1_000));
	copyTrack.write(6000n);
	await clock.advance(Duration.ZERO);
	copyTrack.write(8000n);
	await clock.advance(Duration.ZERO);
	const items: { kind: "group" | "gap"; start: bigint; end?: bigint }[] = [];
	for (let item = ordered.tryNextItem(); item; item = ordered.tryNextItem()) {
		items.push(item.kind === "group" ? { kind: item.kind, start: item.group.start } : item);
	}
	expect(items).toContainEqual({ kind: "group", start: 6000n });
	expect(
		items.some((item) => item.kind === "gap" && item.end !== undefined && item.start <= 2000n && 2000n < item.end),
	).toBe(true);
	expect(
		items.some((item) => item.kind === "gap" && item.end !== undefined && item.start <= 6000n && 6000n < item.end),
	).toBe(false);
});

test("a route switch keeps the track maxAge clamp while the new copy is pending", async () => {
	const { clock } = manual();
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const pa = defined(a.createTrack("seq", { timescale: Timescale.MILLI, maxAge: Duration.secs(2) }));
	hooks.receiveTrack(pa);
	const requestsA = pa.requests();
	const fillsA: FillGroups[] = [];
	const drainA = (async () => {
		for (;;) {
			const fill = await requestsA.requestedFill();
			if (!fill) break;
			fillsA.push(fill);
		}
	})();
	front.serve(a.consume());
	const ordered = front.consumer
		.track("seq")
		.subscribe(withMax({ delay: { max: Duration.secs(5) } }))
		.ordered();
	const readItems = () => {
		const out: string[] = [];
		for (let item = ordered.tryNextItem(); item; item = ordered.tryNextItem()) {
			out.push(
				item.kind === "gap"
					? `gap ${item.start}..${item.end} (${toStreamCode(item.error)})`
					: `group ${item.group.start}`,
			);
		}
		return out;
	};
	defer(() => {
		requestsA.close();
		ordered.close();
		front.consumer.close();
		a.close();
		b.close();
		void drainA;
	});

	const g0 = hooks.createEmpty(pa, 0n);
	g0.writeFrame(textFrame("0", Timestamp.fromMillis(0)));
	g0.finish();
	await clock.advance(Duration.ZERO);
	expect(readItems()).toEqual(["group 0"]);

	hooks.dropTrackGroups(pa, 2n, 3n, staleHole(2_000));
	await clock.advance(Duration.ZERO);
	expect(readItems()).toEqual([]);

	// Switch to B while its track request is still pending (no info yet), poll, then accept B.
	const requestedB = wireOf(b).requested();
	front.serve(b.consume());
	await clock.advance(Duration.ZERO);
	expect(readItems()).toEqual([]);

	const pb1 = defined(await requestedB).accept({ timescale: Timescale.MILLI, maxAge: Duration.secs(2) });
	const followUp = wireOf(b).requested();
	await settle();
	const r2 = await Promise.race([followUp, Promise.resolve(undefined)]);
	const pb = r2 ? r2.accept({ timescale: Timescale.MILLI, maxAge: Duration.secs(2) }) : pb1;
	hooks.receiveTrack(pb);
	const requestsB = pb.requests();
	const fillsB: FillGroups[] = [];
	const drainB = (async () => {
		for (;;) {
			const fill = await requestsB.requestedFill();
			if (!fill) break;
			fillsB.push(fill);
		}
	})();
	defer(() => {
		requestsB.close();
		void drainB;
	});

	hooks.skipTrackGroups(pa, 1n, 2n);
	hooks.skipTrackGroups(pb, 1n, 2n);
	const g3 = hooks.createEmpty(pb, 3n);
	g3.writeFrame(textFrame("3", Timestamp.fromMillis(3)));
	g3.finish();
	await clock.advance(Duration.ZERO);
	await settle();
	expect(readItems()).toEqual([`gap 2..3 (${StreamCode.Old})`, "group 3"]);
	expect(fillsA.length).toBe(0);
	expect(fillsB.length).toBe(0);
});

for (const nested of [false, true]) {
	test(`a widened budget recovers the switch boundary (nested=${nested})`, async () => {
		const { clock } = manual();
		const front = new Front();
		const inner = new Front();
		const sources = [new BroadcastProducer(), new BroadcastProducer()];
		const [ta, tb] = sources.map(copy);
		if (nested) {
			inner.serve(sources[0].consume());
			front.serve(inner.consumer);
		} else front.serve(sources[0].consume());
		const sub = hooks.serves(front.consumer.track("seq").subscribe(withMax({ delay: { max: Duration.secs(1) } })));
		defer(() => {
			sub.close();
			front.consumer.close();
			inner.consumer.close();
			for (const source of sources) source.close();
		});
		ta.write(0n);
		const held = defined(sub.tryRecvGroup());
		expect(held.start).toBe(0n);
		if (!nested) held.close();
		else defer(() => held.close());
		ta.write(1n);

		front.serve(sources[1].consume());
		await clock.advance(Duration.ZERO);
		tb.write(2n);
		const two = defined(sub.tryRecvGroup());
		expect(two.start).toBe(2n);
		two.close();
		await clock.advance(Duration.millis(1_500));
		tb.write(3n);
		const three = defined(sub.tryRecvGroup());
		expect(three.start).toBe(3n);
		three.close();
		if (nested) {
			// The lease keeps the copy while an idle read skips 1. Once 2 goes stale too,
			// handing out 4 must still leave the gap at 1 open for a wider budget.
			expect(sub.tryRecvGroup()).toBeUndefined();
			await clock.advance(Duration.millis(1_100));
			tb.write(4n);
			expect(drain(sub)).toEqual([4n]);
		}
		sub.update(withMax({ delay: { max: Duration.secs(nested ? 3 : 2) } }));
		expect(drain(sub)).toEqual([1n]);
	});
}

// A replaced copy's unread late groups stay owed while it is past the reader's budget, so a later
// widened budget still reads them though the serving copy handed out groups meanwhile, as one
// track's skipped groups stay owed to a wider budget. Mirrors the Rust
// `a_widened_budget_reads_an_expired_copys_groups_past_a_hand_out`.
test("a widened budget reads an expired copy's groups past a hand-out", async () => {
	for (const routed of [false, true]) {
		const { clock, installed } = manual();
		try {
			const front = new Front();
			const a = new BroadcastProducer();
			const b = new BroadcastProducer();
			const ta = copy(a);
			const tb = copy(b);
			front.serve(a.consume());
			const budget = withMax({ delay: { max: Duration.millis(1_000) } });
			const sub = hooks.serves(
				routed ? front.consumer.track("seq").subscribe(budget) : ta.producer.subscribe(budget),
			);
			ta.write(0n);
			ta.write(5n);
			// Held, so the replaced copy stays subscribed once it expires.
			const held = defined(sub.tryRecvGroup());
			expect(held.start).toBe(5n);
			expect(drain(sub)).toEqual([0n]);
			if (routed) {
				front.serve(b.consume());
				await settle();
			}
			const serving = routed ? tb : ta;
			serving.write(6n);
			await clock.advance(Duration.millis(900));
			expect(drain(sub)).toEqual([6n]);
			await clock.advance(Duration.millis(50));
			for (const key of [4n, 2n, 1n]) ta.write(key);
			serving.write(7n);
			// Newest first, so the late groups are left unread.
			const seven = defined(sub.tryRecvGroup());
			expect(seven.start, `routed ${routed}`).toBe(7n);
			// The replaced copy expires, and 2 and 1 go stale by 4 under the reader's budget.
			await clock.advance(Duration.millis(1_450));
			serving.write(8n);
			expect(drain(sub), `routed ${routed}`).toEqual([8n]);
			// Wide enough to read the copy again and keep 2 and 1, not 4: 5 arrived past it.
			sub.update(withMax({ delay: { max: Duration.millis(2_000) } }));
			expect(drain(sub), `routed ${routed}`).toEqual([2n, 1n]);

			seven.close();
			held.close();
			sub.close();
			front.consumer.close();
			a.close();
			b.close();
		} finally {
			installed.close();
		}
	}
});

// Late groups that land on a replaced copy only after it expired, so no read of it ever looked at
// them, stay owed past the serving copy's hand-out to a later widened budget, as one track's
// arrivals do. Mirrors the Rust
// `a_widened_budget_reads_late_groups_landing_on_an_expired_copy_past_a_hand_out`.
test("a widened budget reads late groups landing on an expired copy past a hand-out", async () => {
	for (const routed of [false, true]) {
		const { clock, installed } = manual();
		try {
			const front = new Front();
			const a = new BroadcastProducer();
			const b = new BroadcastProducer();
			const ta = copy(a);
			const tb = copy(b);
			front.serve(a.consume());
			const budget = withMax({ delay: { max: Duration.millis(1_000) } });
			const sub = hooks.serves(
				routed ? front.consumer.track("seq").subscribe(budget) : ta.producer.subscribe(budget),
			);
			ta.write(0n);
			ta.write(5n);
			// Held, so the replaced copy stays subscribed once it expires.
			const held = defined(sub.tryRecvGroup());
			expect(held.start).toBe(5n);
			expect(drain(sub)).toEqual([0n]);
			if (routed) {
				front.serve(b.consume());
				await settle();
			}
			const serving = routed ? tb : ta;
			serving.write(6n);
			await clock.advance(Duration.millis(900));
			expect(drain(sub)).toEqual([6n]);
			// A budget past 6 superseding it, the replaced copy expires and goes unread.
			await clock.advance(Duration.millis(1_500));
			expect(drain(sub)).toEqual([]);
			for (const key of [4n, 2n, 1n]) ta.write(key);
			serving.write(7n);
			// Newest first, so the late groups are left unread.
			const seven = defined(sub.tryRecvGroup());
			expect(seven.start, `routed ${routed}`).toBe(7n);
			// Wide enough to read the copy again and keep 2 and 1, not 4: 5 arrived past it.
			sub.update(withMax({ delay: { max: Duration.millis(2_000) } }));
			expect(drain(sub), `routed ${routed}`).toEqual([2n, 1n]);

			seven.close();
			held.close();
			sub.close();
			front.consumer.close();
			a.close();
			b.close();
		} finally {
			installed.close();
		}
	}
});

// A leased copy's unread groups stop holding back the fold once the track's max age passed, as no
// widened budget reads them then. Mirrors the Rust
// `an_expired_copy_past_its_max_age_bound_holds_back_no_gap`.
test("an expired copy past its max age bound holds back no gap", async () => {
	const { clock } = manual();
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copyOf(defined(a.createTrack("seq", { maxAge: Duration.millis(2_000) })));
	const tb = copyOf(defined(b.createTrack("seq", { maxAge: Duration.millis(2_000) })));
	front.serve(a.consume());
	const sub = hooks.serves(
		front.consumer.track("seq").subscribe(withMax({ delay: { max: Duration.millis(1_000) } })),
	);
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	ta.write(0n);
	ta.write(5n);
	// Held, so the replaced copy stays subscribed once it expires.
	const held = defined(sub.tryRecvGroup());
	expect(drain(sub)).toEqual([0n]);
	front.serve(b.consume());
	await settle();
	tb.write(6n);
	await clock.advance(Duration.millis(900));
	expect(drain(sub)).toEqual([6n]);
	await clock.advance(Duration.millis(50));
	for (const key of [4n, 2n, 1n]) ta.write(key);
	tb.write(7n);
	// Newest first, so the late groups are left unread.
	const seven = defined(sub.tryRecvGroup());
	expect(seven.start).toBe(7n);
	for (let key = 9n; key < 40n; key += 2n) {
		await clock.advance(Duration.millis(1_100));
		tb.write(key);
		expect(drain(sub)).toEqual([key]);
	}
	// No more than after the first of them, however long the lease lasts.
	expect(hooks.deliveredRuns(sub)).toBe(3);
	seven.close();
	held.close();
});

for (const nested of [false, true]) {
	for (const widen of [false, true]) {
		test(`an open leased boundary group does not pin sparse folding (nested=${nested}, widen=${widen})`, async () => {
			const { clock } = manual();
			const front = new Front();
			const inner = new Front();
			const a = new BroadcastProducer();
			const b = new BroadcastProducer();
			const ta = copyOf(defined(a.createTrack("seq", { maxAge: Duration.millis(2_000) })));
			const tb = copyOf(defined(b.createTrack("seq", { maxAge: Duration.millis(2_000) })));
			if (nested) {
				inner.serve(a.consume());
				front.serve(inner.consumer);
			} else front.serve(a.consume());
			const sub = hooks.serves(
				front.consumer.track("seq").subscribe(withMax({ delay: { max: Duration.millis(1_000) } })),
			);
			defer(() => {
				sub.close();
				front.consumer.close();
				inner.consumer.close();
				a.close();
				b.close();
			});
			ta.write(0n);
			const held = defined(sub.tryRecvGroup());
			const open = ta.write(1n, 1, false);
			front.serve(b.consume());
			await settle();
			for (const key of [2n, 3n]) tb.write(key);
			expect(defined(sub.tryRecvGroup()).start).toBe(3n);
			expect(defined(sub.tryRecvGroup()).start).toBe(2n);
			await clock.advance(Duration.millis(1_100));
			expect(drain(sub), `nested ${nested}`).toEqual([]);
			if (widen) {
				// Widen before B's two-second max age expires. The leased copy must still reoffer group 1.
				sub.update(withMax({ delay: { max: Duration.millis(2_000) } }));
				expect(drain(sub), `nested ${nested}`).toEqual([1n]);
			}
			for (let key = 5n; key < 2_000n; key += 17n) {
				await clock.advance(Duration.millis(1_100));
				tb.write(key);
				expect(drain(sub)).toEqual([key]);
			}
			expect(hooks.deliveredRuns(sub)).toBeLessThanOrEqual(widen ? 4 : 3);
			open.finish();
			held.close();
		});
	}
}

// An expired copy's unread group still fresh by its own successor at the track's max age stays
// owed, so a budget widened past that age reads it, while one stale even at that age is forgotten.
// Mirrors the Rust `a_widened_budget_reads_an_expired_copys_group_fresh_at_its_max_age`.
test("a widened budget reads an expired copy's group fresh at its max age", async () => {
	const { clock } = manual();
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copyOf(defined(a.createTrack("seq", { maxAge: Duration.millis(2_000) })));
	const tb = copyOf(defined(b.createTrack("seq", { maxAge: Duration.millis(2_000) })));
	front.serve(a.consume());
	const sub = hooks.serves(
		front.consumer.track("seq").subscribe(withMax({ delay: { max: Duration.millis(1_000) } })),
	);
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	ta.write(0n);
	ta.write(5n);
	// Held, so the replaced copy stays subscribed once it expires.
	const held = defined(sub.tryRecvGroup());
	expect(drain(sub)).toEqual([0n]);
	front.serve(b.consume());
	await settle();
	tb.write(6n);
	expect(drain(sub)).toEqual([6n]);
	await clock.advance(Duration.millis(900));
	// 3 lands with its successor 4, while 4's successor 5 landed long before.
	ta.write(3n);
	ta.write(4n);
	tb.write(7n);
	// Newest first, so the late groups are left unread.
	const seven = defined(sub.tryRecvGroup());
	expect(seven.start).toBe(7n);
	// The replaced copy expires, past the track's max age since it was replaced.
	await clock.advance(Duration.millis(1_200));
	tb.write(8n);
	expect(drain(sub)).toEqual([8n]);
	// Wider than the max age, which still keeps 3 fresh by 4, but not 4 by 5.
	sub.update(withMax({ delay: { max: Duration.millis(3_000) } }));
	expect(drain(sub)).toEqual([3n]);
	seven.close();
	held.close();
});

test("an arrival read takes a replaced copy's buffered group before the new copy's later one", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: Duration.millis(10_000) } }));
	ta.write(0n);
	expect(drain(sub)).toEqual([0n]);
	// Both buffered when the read starts: the lower one comes first.
	ta.write(1n);
	tb.write(2n);
	front.serve(b.consume());
	await settle();
	expect(drain(sub)).toEqual([2n, 1n]);

	sub.close();
	front.consumer.close();
	a.close();
	b.close();
});

test("a fetch still out on the old route moves to the new one", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	// a has the track but not group 5 yet, so its fetch waits on a's request handler.
	const pending = defined(a.createTrack("seq", { maxAge: null })).requests();
	const tb = copy(b);
	tb.write(5n);
	front.serve(a.consume());
	const fetching = front.consumer.track("seq").fetchGroup(5n);
	await settle();
	front.serve(b.consume());
	const group = await fetching;
	expect(dec.decode((await group.readFrame())?.payload)).toBe("5.0");

	pending.close();
	group.close();
	front.consumer.close();
	a.close();
	b.close();
});

// A front's reader reports the serving copy's largest only within its bounds: the cap it sets
// and the start its subscription names.
test("the largest honours the reader's bounds on the serving copy", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const ta = copy(a);
	front.serve(a.consume());
	const capped = front.consumer
		.track("seq")
		.subscribe()
		.withRange({ end: { excluded: 3n } });
	const floored = front.consumer.track("seq").subscribe({ ranges: [{ start: 8n }] });
	for (let key = 0n; key < 5n; key++) ta.write(key);

	const next = capped.largest();
	expect(await isPending(next)).toBe(true);
	capped.withRange({});
	expect(await next).toEqual({ group: 4n, frame: 0 });

	// Time 8 is past the copy's edge, so it starts at group 4, the group containing it, and reports
	// that copy's largest, as the Rust `largest_honours_the_subscription_start_on_the_serving_copy`.
	expect(await floored.largest()).toEqual({ group: 4n, frame: 0 });
	ta.write(8n);
	expect(await floored.largest()).toEqual({ group: 8n, frame: 0 });

	capped.close();
	floored.close();
	front.consumer.close();
	a.close();
});

test("the largest follows the serving copy across a swap without moving back, and ends with the route", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	ta.write(3n);
	expect(await sub.largest()).toEqual({ group: 3n, frame: 0 });
	// A publisher serving the track peeks the same edge.
	expect(hooks.peekLargest(sub).largest).toEqual({ group: 3n, frame: 0 });

	// The route fails: its copy's stream ends, the logical track's does not.
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
	let settled = false;
	const next = sub.largest().finally(() => {
		settled = true;
	});
	await settle();
	expect(settled).toBe(false);

	// The replacement starts behind what is already known.
	tb.write(2n);
	front.serve(b.consume());
	await settle();
	expect(settled).toBe(false);
	tb.write(4n);
	expect(await next).toEqual({ group: 4n, frame: 0 });

	// No route replaces this one: the stream ends with its copy.
	front.conclude();
	const last = sub.largest();
	tb.producer.finish();
	tb.producer.close();
	expect(await last).toBeUndefined();

	sub.close();
	front.consumer.close();
	a.close();
	b.close();
});

const SECOND = Duration.millis(1000);

test.each(["lands", "dropped", "expired"])(
	"an arrival reader gets a group still in flight on the replaced route (%s)",
	async (outcome) => {
		const { clock } = manual();
		const front = new Front();
		const a = new BroadcastProducer();
		const b = new BroadcastProducer();
		const ta = copy(a);
		const tb = copy(b);
		hooks.receiveTrack(ta.producer);
		front.serve(a.consume());
		const sub = front.consumer.track("seq").subscribe(joining(SECOND));
		defer(() => {
			sub.close();
			front.consumer.close();
			a.close();
			b.close();
		});
		ta.write(0n);
		expect(drain(sub)).toEqual([0n]);
		ta.write(2n);
		// The switch splits at 2, below which the old route may still deliver 1.
		front.serve(b.consume());
		await settle();
		tb.write(3n);
		expect(drain(sub)).toEqual([3n, 2n]);
		expect(drain(sub)).toEqual([]);
		expect(ta.producer.demand().wanted.peek()).toBe(true);

		if (outcome === "dropped") hooks.dropTrackGroups(ta.producer, 1n, 2n, { reason: "drop" });
		if (outcome === "expired") await clock.advance(SECOND);
		if (outcome !== "lands") {
			// The groups drained above are released once their close settles.
			await settle();
			expect(drain(sub)).toEqual([]);
			await settle();
			expect(ta.producer.demand().wanted.peek()).toBe(false);
		}
		ta.write(1n);
		expect(drain(sub)).toEqual(outcome === "lands" ? [1n] : []);
	},
);

test("a group read whole still expires once the reader lets go of its copy", async () => {
	const { clock } = manual();
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: SECOND } }));
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	ta.write(0n);
	const group = sub.tryRecvGroup();
	if (!group) throw new Error("expected group 0");
	// Read whole and released, as a publisher does before it drains the stream it wrote it to.
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
	expect(await group.readFrame()).toBeUndefined();
	group.close();
	// Its successor lands on the same copy, starting the budget there.
	const half = SECOND.div(2);
	await clock.advance(half);
	ta.write(1n);
	expect(drain(sub)).toEqual([1n]);

	let expired: Error | undefined;
	void group.expired.then((err) => {
		expired = err;
	});
	// The switch splits at 1, and the replaced copy has nothing left to drain below it: the next
	// read lets go of it, closing its subscription.
	front.serve(b.consume());
	await settle();
	tb.write(2n);
	expect(drain(sub)).toEqual([2n]);
	await settle();
	expect(ta.producer.demand().wanted.peek()).toBe(false);
	await clock.advance(half);
	await settle();
	expect(expired).toBeUndefined();

	await clock.advance(half);
	await settle();
	expect(expired).toBeInstanceOf(StreamError);
	expect((expired as StreamError).code).toBe(StreamCode.Old);
});

test("an ordered reader keeps no copy for a group it passed", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: SECOND } }));
	const next = () => {
		const recv = hooks.tryNextGroup(sub);
		if (recv.kind !== "group") return undefined;
		recv.group.close();
		return recv.group.start;
	};
	ta.write(0n);
	expect(next()).toBe(0n);
	front.serve(b.consume());
	await settle();
	tb.write(2n);
	expect(next()).toBe(2n);
	// Group 2 is released once its close settles.
	await settle();
	expect(next()).toBeUndefined();
	await settle();
	expect(ta.producer.demand().wanted.peek()).toBe(false);

	sub.close();
	front.consumer.close();
	a.close();
	b.close();
});

test.each([true, false])(
	"a group the replaced copy gets late backs the serving copy's (ordered: %p)",
	async (ordered) => {
		const front = new Front();
		const a = new BroadcastProducer();
		const b = new BroadcastProducer();
		const ta = copy(a);
		const tb = copy(b);
		front.serve(a.consume());
		const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
		const view = ordered ? sub.ordered() : undefined;
		const next = () => (view ? view.nextGroup() : sub.recvGroup());
		ta.write(0n);
		(await next())?.close();
		front.serve(b.consume());
		await settle();

		const failing = tb.write(1n, 1, false);
		const group = await next();
		if (group?.start !== 1n) throw new Error("expected group 1");
		expect(dec.decode((await group.readFrame())?.payload)).toBe("1.0");
		// The reader reads on before the old route has group 1 at all.
		const later = next();
		await settle();

		// The old route finishes group 1 only now, and the new route's copy of it fails.
		ta.write(1n, 2);
		hooks.abortGroup(failing, new StreamError(StreamCode.SessionClosed));
		expect(dec.decode((await group.readFrame())?.payload)).toBe("1.1");
		expect(await group.readFrame()).toBeUndefined();

		group.close();
		tb.write(2n);
		expect((await later)?.start).toBe(2n);
		view?.close();
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	},
);

test.each([true, false])("a replaced copy backs a group before its first arrival (ordered: %p)", async (ordered) => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const c = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	const tc = copy(c);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
	const view = ordered ? sub.ordered() : undefined;
	const next = () => (view ? view.nextGroup() : sub.recvGroup());
	ta.write(0n);
	(await next())?.close();
	front.serve(b.consume());
	await settle();
	// Its route fails once replaced: closing cleanly would declare the track ends at group 1.
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
	front.serve(c.consume());
	await settle();

	const failing = tc.write(1n, 1, false);
	const group = await next();
	if (group?.start !== 1n) throw new Error("expected group 1");
	expect(dec.decode((await group.readFrame())?.payload)).toBe("1.0");
	const later = next();
	await settle();

	// b's first group lands only now, and c's copy of it fails.
	tb.write(1n, 2);
	hooks.abortGroup(failing, new StreamError(StreamCode.SessionClosed));
	expect(dec.decode((await group.readFrame())?.payload)).toBe("1.1");
	expect(await group.readFrame()).toBeUndefined();

	group.close();
	tc.write(2n);
	expect((await later)?.start).toBe(2n);
	view?.close();
	sub.close();
	front.consumer.close();
	a.close();
	b.close();
	c.close();
});

test("a clean end waits for a group the replaced copy still carries", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: SECOND } }));
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	ta.write(0n);
	ta.write(2n);
	expect(drain(sub)).toEqual([2n, 0n]);

	// The new route has only the group already handed out, and ends there.
	tb.write(2n);
	tb.producer.finish();
	tb.producer.close();
	front.serve(b.consume());
	await settle();
	const next = sub.recvGroup();
	expect(await isPending(next)).toBe(true);

	ta.write(1n);
	expect((await next)?.start).toBe(1n);
	expect(await sub.recvGroup()).toBeUndefined();
});

test("a group-only reader of a finite track settles closed and lets go of its copy", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const ta = copy(a);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	ta.write(0n);
	// Declared but still open, so the copy's subscription is what holds the demand.
	ta.producer.finishAt({ group: 1n, frame: 0 });
	expect(drain(sub)).toEqual([0n]);
	expect(await sub.recvGroup()).toBeUndefined();
	await settle();
	expect(sub.closed.peek()).toBeNull();
	expect(ta.producer.demand().wanted.peek()).toBe(false);

	sub.close();
	front.consumer.close();
	a.close();
});

test("a group-only fork of a finite track settles closed and lets go of its copy", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const ta = copy(a);
	front.serve(a.consume());
	const parent = front.consumer.track("seq").subscribe();
	const fork = parent.fork();
	parent.close();
	ta.write(0n);
	ta.producer.finishAt({ group: 1n, frame: 0 });
	expect(drain(fork)).toEqual([0n]);
	expect(await fork.recvGroup()).toBeUndefined();
	await settle();
	expect(fork.closed.peek()).toBeNull();
	expect(ta.producer.demand().wanted.peek()).toBe(false);

	fork.close();
	front.consumer.close();
	a.close();
});

test("an end a replaced copy declared holds across a swap", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	ta.write(0n);
	ta.producer.finishAt({ group: 2n, frame: 0 });
	await settle();

	// b serves before its subscription learns the end.
	front.serve(b.consume());
	await settle();
	expect(hooks.subscriberEnd(sub)).toEqual({ group: 2n, frame: 0 });
	expect(await sub.finished()).toEqual({ group: 2n, frame: 0 });

	// A copy declaring another end leaves the first one.
	hooks.endTrack(tb.producer, { group: 3n, frame: 0 });
	await settle();
	expect(sub.closed.peek()).not.toBeInstanceOf(Error);
	expect(hooks.subscriberEnd(sub)).toEqual({ group: 2n, frame: 0 });

	sub.close();
	front.consumer.close();
	a.close();
	b.close();
});

test("a replaced copy whose session closed binds no end", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	await settle();
	ta.write(0n);
	await settle();
	expect(drain(sub)).toEqual([0n]);

	front.serve(b.consume());
	await settle();
	// A session close, local or remote, cancels the copy: a failed route, not an end at group 1.
	hooks.abortTrack(ta.producer, new SessionError(SessionCode.Cancel));
	tb.write(1n);
	await settle();
	expect(drain(sub)).toEqual([1n]);
	expect(hooks.subscriberEnd(sub)).toBeUndefined();
	expect(sub.closed.peek()).toBeUndefined();

	sub.close();
	front.consumer.close();
	a.close();
	b.close();
});

test("largest ends once the serving copy reaches its end, with the front still open", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const ta = copy(a);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	ta.write(0n);
	ta.producer.finishAt({ group: 1n, frame: 0 });
	expect(await sub.largest()).toEqual({ group: 0n, frame: 0 });
	const next = sub.largest();
	expect(await isPending(next)).toBe(false);
	expect(await next).toBeUndefined();

	sub.close();
	front.consumer.close();
	a.close();
});

test("closing with an abort rejects a pending frame read of a group handed out", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const ta = copy(a);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	ta.write(0n, 1, false);
	const group = await sub.recvGroup();
	if (!group) throw new Error("expected group 0");
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
	const read = group.readFrame();
	const abort = new Error("aborted");
	sub.close(abort);
	await expect(read).rejects.toBe(abort);

	front.consumer.close();
	a.close();
});

test("closing with an abort settles a recovery in flight with it", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	const stalled = ta.write(0n, 1, false);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	const group = sub.tryRecvGroup();
	if (!group) throw new Error("expected group 0");
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");

	// The next route does not have the group yet: recovery fetches it there and waits.
	front.serve(b.consume());
	await settle();
	hooks.abortGroup(stalled, new StreamError(StreamCode.SessionClosed));
	const read = group.readFrame();
	await settle();
	const abort = new Error("aborted");
	sub.close(abort);
	// A replacement arriving afterwards is not adopted.
	tb.write(0n, 2);
	await expect(read).rejects.toBe(abort);

	front.consumer.close();
	a.close();
	b.close();
});

test("clean close backfills a lost drain before the next group read", async () => {
	const { clock } = manual();
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: null } }));
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	ta.write(0n);
	await settle();
	expect(drain(sub)).toEqual([0n]);
	ta.write(1n);
	ta.write(2n);
	ta.write(3n);
	tb.write(3n);
	front.serve(b.consume());
	await settle();
	// The switch leaves groups 1 and 2 to the replaced copy, so it asks the serving route for
	// neither.
	const held = defined(sub.tryRecvGroup());
	defer(() => held.close());
	expect(held.start).toBe(3n);
	expect(askedFor(tb.producer, 1n)).toBe(false);
	clock.jump(Duration.millis(DEFAULT_EXPIRY.asMillis() + 1000));
	ta.write(4n);
	tb.write(1n);
	tb.write(2n);
	tb.write(4n);
	tb.producer.finish();
	tb.producer.close();
	// Only the clean-close callback can notice the lost drain and ask for the backlog.
	await settle();
	expect(sub.closed.peek()).toBeNull();
	expect(drain(sub)).toEqual([4n, 2n, 1n]);
	expect(await sub.recvGroup()).toBeUndefined();
});

test.each(["lands", "expired"])(
	"the serving copy closing cleanly settles closed once a group the replaced copy may carry is in (%s)",
	async (outcome) => {
		const { clock } = manual();
		const front = new Front();
		const a = new BroadcastProducer();
		const b = new BroadcastProducer();
		const ta = copy(a);
		const tb = copy(b);
		front.serve(a.consume());
		const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: SECOND } }));
		defer(() => {
			sub.close();
			front.consumer.close();
			a.close();
			b.close();
		});
		ta.write(0n);
		ta.write(2n);
		expect(drain(sub)).toEqual([2n, 0n]);

		// The new route has only the group already handed out, and ends there. Nothing reads.
		tb.write(2n);
		tb.producer.finish();
		tb.producer.close();
		front.serve(b.consume());
		await settle();
		expect(sub.closed.peek()).toBeUndefined();

		if (outcome === "lands") ta.write(1n);
		else await clock.advance(SECOND);
		await settle();
		// Settled like a direct reader's, with the group that landed still readable.
		expect(sub.closed.peek()).toBeNull();
		expect(drain(sub)).toEqual(outcome === "lands" ? [1n] : []);
		expect(await sub.recvGroup()).toBeUndefined();
		await settle();
		expect(ta.producer.demand().wanted.peek()).toBe(false);
	},
);

// Lowering a resumed reader's floor offers the groups below the old floor that only a copy it
// already let go cached: the serving route is asked for just those, whether it caches them or
// gets them once asked. An ordered reader never goes back, so it asks for nothing.
test.each([
	[true, false],
	[false, false],
	[true, true],
])(
	"a lowered floor asks the serving route for a released copy's groups (cached=%p, ordered=%p)",
	async (cached, ordered) => {
		const { clock } = manual();
		const front = new Front();
		const a = new BroadcastProducer();
		const b = new BroadcastProducer();
		const ta = copy(a);
		const tb = copy(b);
		front.serve(a.consume());
		const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
		const inOrder = ordered ? sub.ordered() : undefined;
		const read = () => {
			const keys: bigint[] = [];
			const next = () => (inOrder ? inOrder.tryNextGroup() : sub.tryRecvGroup());
			for (let group = next(); group; group = next()) {
				keys.push(group.start);
				group.close();
			}
			return keys;
		};
		const asked = () => tb.producer.subscription.peek()?.ranges?.[0]?.start;
		defer(() => {
			sub.close();
			front.consumer.close();
			a.close();
			b.close();
		});
		sub.withRange({ start: { included: 4n } });
		await clock.advance(Duration.ZERO);
		for (let key = 0n; key < 6n; key++) ta.write(key);
		expect(read()).toEqual(ordered ? [4n, 5n] : [5n, 4n]);

		if (cached) for (let key = 0n; key < 6n; key++) tb.write(key);
		front.serve(b.consume());
		await clock.advance(Duration.ZERO);
		tb.write(6n);
		expect(read()).toEqual([6n]);
		await clock.advance(Duration.ZERO);
		expect(ta.producer.demand().wanted.peek()).toBe(false);
		expect(asked()).toBe(5n);

		sub.withRange({ start: { included: 1n } });
		await clock.advance(Duration.ZERO);
		expect(asked()).toBe(ordered ? 5n : 1n);
		if (!cached) {
			expect(read()).toEqual([]);
			for (let key = 1n; key < 4n; key++) tb.write(key);
		}
		expect(read()).toEqual(ordered ? [] : [3n, 2n, 1n]);
		tb.write(7n);
		expect(read()).toEqual([7n]);
	},
);

test("a clean end keeps the serving copy while a group read from a replaced one may continue from it", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	ta.write(0n);
	expect(drain(sub)).toEqual([0n]);
	// Group 1, the boundary, is handed out from the old route, its first frame still unread.
	const stalled = ta.write(1n, 1, false);
	front.serve(b.consume());
	await settle();
	const group = await sub.recvGroup();
	if (group?.start !== 1n) throw new Error("expected group 1");

	// The new route has all of group 1 and ends there.
	tb.write(1n, 2);
	tb.producer.finish();
	tb.producer.close();
	await settle();
	expect(sub.closed.peek()).toBeNull();
	expect(dec.decode((await group.readFrame())?.payload)).toBe("1.0");

	// The old route fails: the group continues from the copy that ended.
	hooks.abortGroup(stalled, new StreamError(StreamCode.SessionClosed));
	expect(dec.decode((await group.readFrame())?.payload)).toBe("1.1");
	expect(await group.readFrame()).toBeUndefined();
	group.close();
});

// Once the track ended cleanly, a group still read whose route dies continues from the copy the
// front serves next, and fails rather than waiting once the front concluded. Mirrors the Rust
// `a_finished_tracks_fetch_moves_off_a_dying_route`, for a subscribed group.
test.each([true, false])("an ended track's group moves off a dying route (rerouted: %p)", async (rerouted) => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	// The dying route fails the fetch of the rest too.
	const failure = new StreamError(StreamCode.SessionClosed);
	front.serve(counted(a, () => Promise.reject(failure)).route);
	const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: Duration.millis(3_600_000) } }));
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	const open = ta.write(0n, 1, false);
	const group = await sub.recvGroup();
	if (group?.start !== 0n) throw new Error("expected group 0");
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
	ta.producer.finish();
	expect(await sub.recvGroup()).toBeUndefined();
	expect(sub.closed.peek()).toBeNull();

	// The route dies under the open group.
	hooks.abortGroup(open, failure);
	const read = group.readFrame();
	expect(await isPending(read)).toBe(true);
	if (!rerouted) {
		front.consumer.close();
		expect(read).rejects.toBe(failure);
		return;
	}
	tb.write(0n, 2);
	front.serve(b.consume());
	expect(dec.decode((await read)?.payload)).toBe("0.1");
	expect(await group.readFrame()).toBeUndefined();
	group.close();
});

// A rerouted copy is judged as the reader is: a wire fetch reading history its new route already
// reached adds no demand there, while any other reader asks its range.
test.each([true, false])("a rerouted copy is judged as a fetch (fetches: %p)", async (fetches) => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	const failure = new StreamError(StreamCode.SessionClosed);
	front.serve(counted(a, () => Promise.reject(failure)).route);
	const sub = front.consumer.track("seq").subscribe({ ranges: [{ start: 0n, end: 2n }] });
	hooks.fetches(sub, fetches);
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	const open = ta.write(0n, 1, false);
	const group = await sub.recvGroup();
	if (group?.start !== 0n) throw new Error("expected group 0");
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
	ta.producer.finish();
	expect(await sub.recvGroup()).toBeUndefined();

	// The route dies under the open group, and the new one already holds the whole range.
	hooks.abortGroup(open, failure);
	const read = group.readFrame();
	tb.write(0n, 2);
	tb.write(1n);
	tb.write(2n);
	front.serve(b.consume());
	expect(dec.decode((await read)?.payload)).toBe("0.1");
	expect(tb.producer.subscription.peek() === undefined).toBe(fetches);
	expect(await group.readFrame()).toBeUndefined();
	group.close();
});

// A copy rerouted after the clean end that caches the rest of a failed group continues it, even once
// the front concluded and the dying route can't fetch.
test("an ended track's group continues from a rerouted copy's cache once the front concluded", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	const failure = new StreamError(StreamCode.SessionClosed);
	front.serve(counted(a, () => Promise.reject(failure)).route);
	const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: Duration.millis(3_600_000) } }));
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	// Its frame stays unread, so the group never stalls onto the rerouted copy.
	const open = ta.write(0n, 1, false);
	const group = await sub.recvGroup();
	if (group?.start !== 0n) throw new Error("expected group 0");
	ta.producer.finish();
	expect(await sub.recvGroup()).toBeUndefined();

	tb.write(0n, 2);
	front.serve(counted(b, () => Promise.reject(failure)).route);
	await settle();
	front.consumer.close();
	await settle();
	hooks.abortGroup(open, failure);
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.1");
	expect(await group.readFrame()).toBeUndefined();
	group.close();
});

// The copy a front serves after the clean end only continues the groups still read: it hands out
// nothing, not even a group below the end the reader never got. Mirrors the Rust
// `a_reader_stays_on_the_copy_its_track_finished_on`.
test("an ended track's reader hands out nothing from the copy served after the end", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	const failure = new StreamError(StreamCode.SessionClosed);
	front.serve(counted(a, () => Promise.reject(failure)).route);
	const sub = front.consumer
		.track("seq")
		.subscribe(withMax({ order: "ascending", delay: { max: Duration.millis(3_600_000) } }));
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	const open = ta.write(1n, 1, false);
	ta.write(3n);
	const group = await sub.recvGroup();
	if (group?.start !== 1n) throw new Error("expected group 1");
	expect(drain(sub)).toEqual([3n]);
	ta.producer.finish();
	expect(await sub.recvGroup()).toBeUndefined();

	// The copy served next holds group 2, which the copy the track ended on never had.
	tb.write(1n, 2);
	tb.write(2n);
	tb.write(3n);
	front.serve(b.consume());
	await settle();
	expect(drain(sub)).toEqual([]);
	expect(sub.closed.peek()).toBeNull();

	// It still continues the group read once its route dies.
	expect(dec.decode((await group.readFrame())?.payload)).toBe("1.0");
	hooks.abortGroup(open, failure);
	expect(dec.decode((await group.readFrame())?.payload)).toBe("1.1");
	expect(await group.readFrame()).toBeUndefined();
	group.close();
	expect(drain(sub)).toEqual([]);
});

// Once the track ended cleanly, a copy kept for a group it may still deliver can claim another
// end without failing the reader: `closed` and the reads agree.
test("a retained copy declaring another end after a clean end fails nothing", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: SECOND } }));
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	ta.write(0n);
	ta.write(2n);
	expect(drain(sub)).toEqual([2n, 0n]);

	// The new route ends at 3, while the old one still owes group 1.
	tb.write(2n);
	tb.producer.finishAt({ group: 3n, frame: 0 });
	tb.producer.finish();
	tb.producer.close();
	front.serve(b.consume());
	await settle();
	ta.write(1n);
	await settle();
	expect(sub.closed.peek()).toBeNull();

	// The copy still holding group 1 claims another end.
	ta.producer.finishAt({ group: 5n, frame: 0 });
	ta.write(4n);
	await settle();
	expect(hooks.subscriberEnd(sub)).toEqual({ group: 3n, frame: 0 });
	expect((await sub.recvGroup())?.start).toBe(1n);
	expect(await sub.recvGroup()).toBeUndefined();
	expect(sub.closed.peek()).toBeNull();
});

test("a clean end keeps the serving copy while a group handed out before the swap may continue from it", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	// Group 0 is handed out while the old route is the only one.
	const stalled = ta.write(0n, 1, false);
	const group = await sub.recvGroup();
	if (group?.start !== 0n) throw new Error("expected group 0");
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");

	// The new route has all of group 0 and ends there.
	front.serve(b.consume());
	await settle();
	tb.write(0n, 2);
	tb.producer.finish();
	tb.producer.close();
	await settle();
	expect(sub.closed.peek()).toBeNull();

	// The old route fails: the group continues from the copy that ended.
	hooks.abortGroup(stalled, new StreamError(StreamCode.SessionClosed));
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.1");
	expect(await group.readFrame()).toBeUndefined();
	group.close();
});

// A copy contradicting another's end breaks the track's identity, which hurts only this track:
// the first end stands and the reader never fails over it.
test.each(["handed out", "buffered"])("an end below a group another copy %s leaves the first end", async (seen) => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe();
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	ta.write(5n);
	ta.producer.finishAt({ group: 6n, frame: 0 });
	if (seen === "handed out") expect(drain(sub)).toEqual([5n]);
	front.serve(b.consume());
	await settle();

	// The new route ends the track before a group the old one has.
	tb.producer.finishAt({ group: 3n, frame: 0 });
	await settle();
	expect(drain(sub)).toEqual(seen === "handed out" ? [] : [5n]);
	expect(await sub.finished()).toEqual({ group: 6n, frame: 0 });
	expect(sub.closed.peek()).not.toBeInstanceOf(Error);
});

test.each([
	["fails", (answer: Lister) => answer.abort(new Error("old route failed"))],
	["ends", (answer: Lister) => answer.end()],
	["changes", (answer: Lister) => answer.add("gone", { type: "track", info: INFO })],
])("a listing follows the source that took over as the old one's listing %s", async (_, end) => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const from = a.consume();
	// The old source's listing is answered, as a session answers its peer's.
	const answer = wireOf(from).lister();
	answer.synced();
	defined(b.createTrack("seq"));
	front.serve(from);
	const tracks = front.consumer.tracks();
	defer(() => {
		tracks.close();
		answer.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	expect(await tracks.next()).toMatchObject({ kind: "synced" });

	// The new source takes over just as the old source's listing settles, which a later
	// reader of it sees at the same moment the front's reader does.
	const witness = from.tracks();
	expect(await witness.next()).toMatchObject({ kind: "synced" });
	const takeover = () => front.serve(b.consume());
	const settled = witness.next().then(takeover, takeover);
	end(answer);
	await settled;
	expect(await tracks.next()).toMatchObject({ kind: "added", name: "seq" });
	defined(b.createTrack("late"));
	expect(await tracks.next()).toMatchObject({ kind: "added", name: "late" });
});

test.each([StreamCode.Unroutable, StreamCode.SessionClosed])(
	"a listing survives a route failure (%p) before takeover",
	async (code) => {
		const front = new Front();
		const a = new BroadcastProducer();
		const b = new BroadcastProducer();
		const from = a.consume();
		const to = b.consume();
		const first = wireOf(from).lister();
		const second = wireOf(to).lister();
		front.serve(from);
		const tracks = front.consumer.tracks();
		defer(() => {
			tracks.close();
			first.close();
			second.close();
			front.consumer.close();
			a.close();
			b.close();
		});
		first.add("a", { type: "track", info: INFO });
		first.synced();
		expect(await tracks.next()).toMatchObject({ kind: "added", name: "a" });
		expect(await tracks.next()).toEqual({ kind: "synced" });
		first.abort(new StreamError(code));
		const added = tracks.next();
		expect(await isPending(added)).toBe(true);

		front.serve(to);
		second.add("b", { type: "track", info: INFO });
		expect(await added).toMatchObject({ kind: "added", name: "b" });
		const joining = front.consumer.tracks();
		defer(() => joining.close());
		for (const name of ["a", "b"]) expect(await joining.next()).toMatchObject({ kind: "added", name });
		const removal = joining.next();
		expect(await isPending(removal)).toBe(true);
		second.synced();
		expect(await removal).toMatchObject({ kind: "removed", name: "a" });
		expect(await joining.next()).toEqual({ kind: "synced" });
		expect(await tracks.next()).toMatchObject({ kind: "removed", name: "a" });
	},
);

test("a parked listing asks a surviving route again when the table moves", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const from = a.consume();
	const answer = wireOf(from).lister();
	front.serve(from);
	const tracks = front.consumer.tracks();
	defer(() => {
		tracks.close();
		answer.close();
		front.consumer.close();
		a.close();
	});
	answer.add("a", { type: "track", info: INFO });
	answer.synced();
	expect(await tracks.next()).toMatchObject({ kind: "added", name: "a" });
	expect(await tracks.next()).toEqual({ kind: "synced" });
	answer.abort(new StreamError(StreamCode.SessionClosed));
	await settle();
	for (const name of ["b", "c"]) {
		front.moved();
		answer.add("a", { type: "track", info: INFO });
		answer.add(name, { type: "track", info: INFO });
		expect(await tracks.next()).toMatchObject({ kind: "added", name });
		answer.abort(new StreamError(StreamCode.Unroutable));
		const removal = tracks.next();
		expect(await isPending(removal)).toBe(false);
		expect(await removal).toMatchObject({ kind: "removed", name });
	}
	const joining = front.consumer.tracks();
	defer(() => joining.close());
	expect(await joining.next()).toMatchObject({ kind: "added", name: "a" });
	const next = joining.next();
	expect(await isPending(next)).toBe(true);
	front.moved();
	answer.synced();
	expect(await next).toMatchObject({ kind: "removed", name: "a" });
	expect(await joining.next()).toEqual({ kind: "synced" });
	expect(await tracks.next()).toMatchObject({ kind: "removed", name: "a" });
	const denied = new StreamError(StreamCode.Unauthorized);
	answer.abort(denied);
	await expect(tracks.next()).rejects.toBe(denied);
});

test("a stream reset retries once even before listing sync", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const from = a.consume();
	const answer = wireOf(from).lister();
	front.serve(from);
	const tracks = front.consumer.tracks();
	defer(() => {
		tracks.close();
		answer.close();
		front.consumer.close();
		a.close();
	});
	answer.add("a", { type: "track", info: INFO });
	expect(await tracks.next()).toMatchObject({ kind: "added", name: "a" });
	answer.abort(new StreamError(StreamCode.Cancel));
	await settle();
	expect(answer.wanted.peek()).toBe(true);
	expect(await tracks.next()).toMatchObject({ kind: "removed", name: "a" });
	answer.synced();
	expect(await tracks.next()).toEqual({ kind: "synced" });

	const reset = new StreamError(StreamCode.Internal);
	answer.abort(reset);
	await settle();
	expect(answer.wanted.peek()).toBe(true);
	answer.abort(reset);
	await settle();
	expect(answer.wanted.peek()).toBe(false);
	await expect(tracks.next()).rejects.toBe(reset);
});

// A source that finished a track and closed just before the front concluded ended its listing
// after that finish, so the front's listing ends after it too.
test("a concluded front's listing keeps its closed source's finishes", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const from = a.consume();
	const answer = wireOf(from).lister();
	answer.add("seq", { type: "track", info: INFO });
	answer.add("live", { type: "track", info: INFO });
	answer.synced();
	front.serve(from);
	const tracks = front.consumer.tracks();
	defer(() => {
		tracks.close();
		answer.close();
		front.consumer.close();
		a.close();
	});
	for (const event of [{ kind: "added", name: "seq" }, { kind: "added", name: "live" }, { kind: "synced" }])
		expect(await tracks.next()).toMatchObject(event);
	answer.finish("seq");
	a.close();
	front.conclude();
	expect(await tracks.next()).toMatchObject({ kind: "finished", name: "seq", type: "track" });
	expect(await tracks.next()).toBeUndefined();
});

// Each source event wakes the listing's wait, which must drop the registrations it made on the
// front's signals instead of leaving a set behind per event.
test("a front's listing leaves no registration behind per event", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const from = a.consume();
	const answer = wireOf(from).lister();
	answer.synced();
	front.serve(from);
	const tracks = front.consumer.tracks();

	// Registrations still pending, by signal: one-shot, so one that fired or was disposed is gone.
	const live = new Map<Signal<unknown>, Set<object>>();
	const changed = Signal.prototype.changed;
	const spy = spyOn(Signal.prototype, "changed").mockImplementation(function (
		this: Signal<unknown>,
		fn?: (value: unknown) => void,
	) {
		const original = changed.bind(this);
		if (!fn) return original();
		const entry = {};
		const pending = live.get(this) ?? new Set();
		live.set(this, pending);
		pending.add(entry);
		const dispose = original((value: unknown) => {
			pending.delete(entry);
			fn(value);
		});
		return () => {
			pending.delete(entry);
			dispose();
		};
	} as typeof changed);
	defer(() => {
		spy.mockRestore();
		tracks.close();
		answer.close();
		front.consumer.close();
		a.close();
	});
	expect(await tracks.next()).toMatchObject({ kind: "synced" });
	for (let i = 0; i < 20; i++) {
		answer.add(`track${i}`, { type: "track", info: INFO });
		expect(await tracks.next()).toMatchObject({ kind: "added", name: `track${i}` });
	}
	expect(Math.max(0, ...[...live.values()].map((pending) => pending.size))).toBeLessThanOrEqual(2);
});

test("only delivery codes are a route failing", () => {
	// Mirrors `only_delivery_codes_are_a_route_failing` in rs/moq-net/src/model/resume/test.rs.
	const delivery = [0x0, 0x1, 0x3, 0x4, 0x31, 0x36];
	const codes = [...Array.from({ length: 0x40 }, (_, code) => code), 64, 64 + 5, 0xffffffff];
	for (const code of codes) {
		expect([code, routeFailed(new StreamError(code as StreamCode))]).toEqual([code, delivery.includes(code)]);
	}
	// The session the copy came through closed: the route went with it.
	expect(routeFailed(new SessionError(SessionCode.Internal))).toBe(true);
	// A dropped producer matches Rust Error::retry() == Retry::Same.
	expect(routeFailed(new Dropped())).toBe(true);
	// Content that failed to parse is the group's under its name.
	expect(routeFailed(new Error("malformed"))).toBe(false);
});

/**
 * A route serving `source` that records the groups it is asked to fetch, through every handle the
 * front clones from it, answering each with `answer` or as `source` would.
 */
function counted(
	source: BroadcastProducer,
	answer?: (key: bigint, options?: FetchOptions) => GroupConsumer | Promise<GroupConsumer> | undefined,
) {
	const asked: bigint[] = [];
	class Counted extends BroadcastConsumer {
		constructor(shared?: never) {
			super(shared);
			const original = wireOf(this).fetchGroup;
			if (!original) throw new Error("a local broadcast fetches from its cache");
			overrideBroadcastWire(this, {
				fetchGroup: (name, key, options) => {
					asked.push(key);
					const answered = answer?.(key, options);
					return answered !== undefined ? Promise.resolve(answered) : original(name, key, options);
				},
			});
		}

		override clone(): Counted {
			return new Counted(this.shareState());
		}

		static of(consumer: BroadcastConsumer): Counted {
			return new Counted((consumer as Counted).shareState());
		}
	}
	return { route: Counted.of(source.consume()), asked };
}

for (const fetched of [false, true]) {
	test.each(["another route", "conclusion"] as const)(
		`an unroutable ${fetched ? "fetched" : "read"} group waits for %s`,
		async (end) => {
			// Mirrors `an_unroutable_group_waits_for_another_route` in rs/moq-net/src/model/resume/test.rs.
			const front = new Front();
			const a = new BroadcastProducer();
			const b = new BroadcastProducer();
			const stalled = copy(a).write(0n, 1, false);
			// Once the group is read, the route still serves the track but no longer holds the group.
			let refusing = false;
			const { route, asked } = counted(a, (key) =>
				refusing ? Promise.reject(new NotFound(`group ${key}`)) : undefined,
			);
			const sub = front.consumer.track("seq").subscribe();
			front.serve(route);
			const group = fetched ? await front.consumer.track("seq").fetchGroup(0n) : sub.tryRecvGroup();
			if (!group) throw new Error("expected group 0");
			expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
			asked.length = 0;
			refusing = true;

			// Its copy loses the route: asking that route again could only answer a refusal.
			hooks.abortGroup(stalled, new StreamError(StreamCode.Unroutable));
			const read = group.readFrame();
			expect(await isPending(read)).toBe(true);
			expect(asked).toEqual([]);

			if (end === "conclusion") {
				// No route will come: the group ends with the withdrawal, not a refusal.
				front.conclude();
				await expect(read).rejects.toMatchObject({ code: StreamCode.Unroutable });
			} else {
				// Another route holds it: the group continues there.
				copy(b).write(0n, 2);
				front.serve(b.consume());
				expect(dec.decode((await read)?.payload)).toBe("0.1");
				expect(await group.readFrame()).toBeUndefined();
			}

			sub.close();
			front.consumer.close();
			a.close();
			b.close();
		},
	);
}

// Mirrors `a_fetched_group_lost_after_the_table_moved_asks_its_route_again` in
// rs/moq-net/src/model/origin/tests.rs: the table moved while the same route still wins, which is the
// news a withdrawn fetched group waits for. Its loss after that move asks the route again at once, and
// one before it once the table moves.
for (const [loss, subscribed] of [
	["after", false],
	["after", true],
	["before", false],
] as const) {
	test(`a fetched group lost ${loss} the table moved asks its route again (${subscribed ? "subscribed" : "fetch only"})`, async () => {
		const front = new Front();
		const a = new BroadcastProducer();
		const first = copy(a);
		const open = first.write(0n, 1, false);
		// Once the group is lost, the route answers its refetch whole, as a route that found the path
		// again does.
		const whole = new BroadcastProducer();
		copy(whole).write(0n, 3);
		let lost = false;
		const { route, asked } = counted(a, (key) =>
			lost ? wireOf(whole.consume()).fetchGroup?.("seq", key) : undefined,
		);
		front.serve(route);
		const sub = subscribed ? front.consumer.track("seq").subscribe() : undefined;
		const group = await front.consumer.track("seq").fetchGroup(0n);
		expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
		asked.length = 0;

		if (loss === "after") {
			front.moved();
			await settle();
		}
		const read = group.readFrame();
		lost = true;
		hooks.abortGroup(open, new StreamError(StreamCode.Unroutable));
		if (loss === "before") {
			// No news since the ask: the route would only refuse again.
			expect(await isPending(read)).toBe(true);
			expect(asked).toEqual([]);
			front.moved();
		}
		expect(dec.decode((await read)?.payload)).toBe("0.1");
		expect(dec.decode((await group.readFrame())?.payload)).toBe("0.2");
		expect(await group.readFrame()).toBeUndefined();
		expect(asked).toEqual([0n]);

		sub?.close();
		front.consumer.close();
		a.close();
		whole.close();
	});
}

/**
 * A group read through frame 0 whose route then resets it while its subscription lives on, with each
 * request for the rest held until the test answers it.
 */
async function cutGroup(fetched: boolean, reset: StreamCode, news = false) {
	const front = new Front();
	const a = new BroadcastProducer();
	const ta = copy(a);
	const open = ta.write(0n, 1, false);
	const requests: PromiseWithResolvers<GroupConsumer>[] = [];
	let holding = false;
	const { route } = counted(a, () => {
		if (!holding) return undefined;
		const request = Promise.withResolvers<GroupConsumer>();
		requests.push(request);
		return request.promise;
	});
	front.serve(route);
	const sub = front.consumer.track("seq").subscribe();
	const group = fetched ? await front.consumer.track("seq").fetchGroup(0n) : defined(sub.tryRecvGroup());
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
	});
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
	holding = true;
	if (news) front.moved();
	hooks.abortGroup(open, new StreamError(reset));
	const read = group.readFrame();
	read.catch(() => {});
	await settle();
	const answer = async (request: number) => {
		const rest = new GroupProducer(0n);
		for (const frame of ["0.0", "0.1"])
			rest.writeFrame({ payload: enc.encode(frame), timestamp: Timestamp.unscaled(rest.start) });
		rest.finish();
		defined(requests[request]).resolve(rest.consume());
		expect(dec.decode((await read)?.payload)).toBe("0.1");
		expect(await group.readFrame()).toBeUndefined();
	};
	const refuse = async (request: number, error: Error) => {
		defined(requests[request]).reject(error);
		await settle();
	};
	return { front, ta, read, requests, answer, refuse };
}

for (const fetched of [false, true]) {
	const kind = fetched ? "fetched" : "subscribed";

	// Mirrors `an_evicted_group_asks_its_route_again_on_news` in rs/moq-net/src/model/resume/test.rs.
	test.each([
		["evicted", StreamCode.Evicted, false],
		// News from before the loss counts too: it may have overtaken the reset.
		["withdrawn after news", StreamCode.Unroutable, true],
	] as const)(`a ${kind} group %s asks its route again on news, however often refused`, async (_, reset, news) => {
		const { front, read, requests, answer, refuse } = await cutGroup(fetched, reset, news);
		for (let asked = 1; asked <= 4; asked++) {
			expect(requests.length).toBe(asked);
			await refuse(asked - 1, new StreamError(StreamCode.Unroutable));
			expect(await isPending(read)).toBe(true);
			expect(requests.length).toBe(asked);
			front.moved();
			await settle();
		}
		expect(requests.length).toBe(5);
		await answer(4);
	});

	test(`a ${kind} group refused after news came asks its route again at once`, async () => {
		const { front, requests, answer, refuse } = await cutGroup(fetched, StreamCode.Evicted);
		front.moved();
		await settle();
		expect(requests.length).toBe(1);
		await refuse(0, new StreamError(StreamCode.Unroutable));
		expect(requests.length).toBe(2);
		await answer(1);
	});

	// Mirrors `a_request_failing_on_a_serving_route_is_asked_once_more` in
	// rs/moq-net/src/model/resume/test.rs.
	test.each([true, false])(
		`a ${kind} group's request failing on a serving route is asked once more (recovers: %p)`,
		async (recovers) => {
			const { front, read, requests, answer, refuse } = await cutGroup(fetched, StreamCode.TooFarBehind);
			await refuse(0, new StreamError(StreamCode.Internal));
			expect(requests.length).toBe(2);
			if (recovers) return answer(1);
			await refuse(1, new StreamError(StreamCode.Cancel));
			await expect(read).rejects.toMatchObject({ code: StreamCode.Cancel });
			front.moved();
			await settle();
			expect(requests.length).toBe(2);
		},
	);

	// A refusal that says the session is going away waits for news, and still counts.
	test(`a ${kind} group's lost requests reach the limit across news`, async () => {
		const { front, read, requests, refuse } = await cutGroup(fetched, StreamCode.Evicted);
		for (let asked = 1; asked <= 2; asked++) {
			expect(requests.length).toBe(asked);
			await refuse(asked - 1, new StreamError(StreamCode.GoingAway));
			expect(await isPending(read)).toBe(true);
			expect(requests.length).toBe(asked);
			front.moved();
			await settle();
		}
		await expect(read).rejects.toBeInstanceOf(StreamError);
		expect(requests.length).toBe(2);
	});

	test(`a ${kind} group's verdict is not asked again on news`, async () => {
		const { front, read, requests, refuse } = await cutGroup(fetched, StreamCode.Evicted);
		await refuse(0, new NotFound("group 0"));
		await expect(read).rejects.toBeInstanceOf(NotFound);
		front.moved();
		await settle();
		expect(requests.length).toBe(1);
	});
}

test("a subscribed group refused by its route is asked for again once the origin's table moves", async () => {
	const { origin, a, b, active, close } = await setup();
	const { producer, write } = copy(a);
	const requests = producer.requests();
	const sub = active.track("seq").subscribe();
	const open = write(0n, 1, false);
	await settle();
	const group = defined(sub.tryRecvGroup());
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");

	hooks.abortGroup(open, new StreamError(StreamCode.Evicted));
	const read = group.readFrame();
	const refused = defined(await requests.requestedFill());
	refused.refuseGroups(0n, 1n, new StreamError(StreamCode.Unroutable));
	refused.close();
	const again = requests.requestedFill();
	expect(await isPending(again)).toBe(true);

	// A dearer route of the identity moves the table while the same route still wins.
	const disposeB = serve(origin, b, 10n);
	await settle();
	await settle();
	expect(await isPending(again)).toBe(false);
	const fill = defined(await again);
	const rest = defined(fill.accept(0n));
	for (const frame of ["0.0", "0.1"].slice(fill.frameStart(0n)))
		rest.writeFrame({ payload: enc.encode(frame), timestamp: Timestamp.unscaled(0n) });
	rest.finish();
	fill.close();
	expect(dec.decode((await read)?.payload)).toBe("0.1");
	expect(await group.readFrame()).toBeUndefined();

	requests.close();
	sub.close();
	disposeB();
	close();
});

// The copy replacing a failed one is asked instead, which only another route brings here.
test("a subscribed group whose copy failed is not asked for again on news", async () => {
	const { front, ta, read, requests, refuse } = await cutGroup(false, StreamCode.Evicted);
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
	await refuse(0, new StreamError(StreamCode.Unroutable));
	front.moved();
	expect(await isPending(read)).toBe(true);
	expect(requests.length).toBe(1);

	const b = new BroadcastProducer();
	defer(() => b.close());
	copy(b).write(0n, 2);
	front.serve(b.consume());
	expect(dec.decode((await read)?.payload)).toBe("0.1");
	expect(requests.length).toBe(1);
});

// A claim whose identity lost the path has no news of its own: the table moved to someone else.
test("a subscribed group under a claim that lost the path is not asked for again", async () => {
	let lost = false;
	const front = new Front(() => lost);
	const a = new BroadcastProducer();
	const open = copy(a).write(0n, 1, false);
	const { route, asked } = counted(a, () =>
		asked.length ? Promise.reject(new StreamError(StreamCode.Unroutable)) : undefined,
	);
	front.serve(route, false, true);
	const sub = front.consumer.track("seq").subscribe();
	const group = defined(sub.tryRecvGroup());
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
	});
	await group.readFrame();
	hooks.abortGroup(open, new StreamError(StreamCode.Evicted));
	const read = group.readFrame();
	read.catch(() => {});
	expect(await isPending(read)).toBe(true);
	expect(asked).toEqual([0n]);
	lost = true;
	front.moved();
	expect(await isPending(read)).toBe(true);
	expect(asked).toEqual([0n]);
});

test("a fetch its route already answered continues the group past that route's abort", async () => {
	// Mirrors `an_answered_fetch_outlives_the_serving_routes_abort` in rs/moq-net/src/model/resume/test.rs.
	const front = new Front();
	const a = new BroadcastProducer();
	const ta = copy(a);
	const stalled = ta.write(0n, 1, false);
	// Once the group is read, the route holds each fetch until the test answers it.
	let answer: ((group: GroupConsumer) => void) | undefined;
	let holding = false;
	const { route } = counted(a, () => {
		if (!holding) return undefined;
		return new Promise<GroupConsumer>((resolve) => {
			answer = resolve;
		});
	});
	front.serve(route);
	const sub = front.consumer.track("seq").subscribe();
	const group = sub.tryRecvGroup();
	if (!group) throw new Error("expected group 0");
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
	holding = true;

	// The copy fails delivering the group: recovery asks the same route for it again.
	hooks.abortGroup(stalled, new StreamError(StreamCode.SessionClosed));
	const read = group.readFrame();
	expect(await isPending(read)).toBe(true);
	if (!answer) throw new Error("expected a recovery fetch");

	// The route answers, then aborts its track before recovery looks again.
	const rest = new GroupProducer(0n);
	for (const frame of ["0.0", "0.1"])
		rest.writeFrame({ payload: enc.encode(frame), timestamp: Timestamp.unscaled(rest.start) });
	rest.finish();
	answer(rest.consume());
	queueMicrotask(() => hooks.abortTrack(ta.producer, new StreamError(StreamCode.app(6), { message: "cut" })));
	expect(dec.decode((await read)?.payload)).toBe("0.1");
	expect(await group.readFrame()).toBeUndefined();

	sub.close();
	front.consumer.close();
	a.close();
});

// A copy's upstream resetting a group's stream as too old judged that copy's subscription, not
// whether the group exists: a reader wider than the budget the copy asked asks the route for the
// rest, as the route would answer its own request, and one no wider takes the verdict. Mirrors
// `a_copys_stale_reset_stands_only_for_a_reader_no_wider` in rs/moq-net/src/model/resume/test.rs.
const staleReaders: [string, track.Subscription][] = [
	["bounded", { ranges: [{ start: 0n, end: 0n }] }],
	["longer", withMax({ delay: { max: Duration.millis(10_000) } })],
	["edge", withMax({ delay: { max: Duration.ZERO } })],
];
for (const [reader, subscription, dropped] of [false, true].flatMap((dropped) =>
	staleReaders.map(([reader, subscription]) => [reader, subscription, dropped] as const),
)) {
	test(`a copy's stale ${dropped ? "drop" : "reset"} stands only for a reader no wider (${reader})`, async () => {
		const front = new Front();
		const a = new BroadcastProducer();
		const ta = copy(a);
		// The copy's upstream subscription asked a live join at the live edge, which its publisher
		// may judge the group under.
		hooks.judgeUnder(ta.producer, 0);
		const arriving = ta.write(0n, 1, false);
		let answer: ((group: GroupConsumer) => void) | undefined;
		let holding = false;
		const { route, asked } = counted(a, () => {
			if (!holding) return undefined;
			return new Promise<GroupConsumer>((resolve) => {
				answer = resolve;
			});
		});
		front.serve(route);
		const sub = front.consumer.track("seq").subscribe(subscription);
		const group = sub.tryRecvGroup();
		if (!group) throw new Error("expected group 0");
		expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
		holding = true;

		hooks.abortGroup(arriving, new StreamError(StreamCode.Old));
		ta.write(1n, 1, false);
		// Lite-07 also names it dropped too old, which the copy records under the budget asked.
		if (dropped) hooks.dropTrackGroups(ta.producer, 0n, 1n, staleHole(0));
		const read = group.readFrame();
		if (reader === "edge") {
			await expect(read).rejects.toMatchObject({ code: StreamCode.Old });
			expect(asked).toEqual([]);
		} else {
			expect(await isPending(read)).toBe(true);
			expect(asked).toEqual([0n]);
			if (!answer) throw new Error("expected a recovery fetch");
			const rest = new GroupProducer(0n);
			for (const frame of ["0.0", "0.1"])
				rest.writeFrame({ payload: enc.encode(frame), timestamp: Timestamp.unscaled(rest.start) });
			rest.finish();
			answer(rest.consume());
			expect(dec.decode((await read)?.payload)).toBe("0.1");
			expect(await group.readFrame()).toBeUndefined();
		}

		sub.close();
		front.consumer.close();
		a.close();
	});
}

// The reader's own fetch answers under the reader's own terms, so a group it delivered failing too
// old ends the read rather than asking the route again. Mirrors `a_fetched_groups_stale_reset_stands`
// in rs/moq-net/src/model/resume/test.rs.
test("a fetched group's stale reset stands", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const ta = copy(a);
	hooks.judgeUnder(ta.producer, 0);
	const arriving = ta.write(0n, 1, false);
	let answer: ((group: GroupConsumer) => void) | undefined;
	let holding = false;
	const { route, asked } = counted(a, () => {
		if (!holding) return undefined;
		return new Promise<GroupConsumer>((resolve) => {
			answer = resolve;
		});
	});
	front.serve(route);
	const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: Duration.millis(10_000) } }));
	const group = sub.tryRecvGroup();
	if (!group) throw new Error("expected group 0");
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
	holding = true;

	hooks.abortGroup(arriving, new StreamError(StreamCode.Old));
	ta.write(1n, 1, false);
	const read = group.readFrame();
	expect(await isPending(read)).toBe(true);
	if (!answer) throw new Error("expected a recovery fetch");
	const rest = new GroupProducer(0n);
	for (const frame of ["0.0", "0.1"])
		rest.writeFrame({ payload: enc.encode(frame), timestamp: Timestamp.unscaled(rest.start) });
	answer(rest.consume());
	expect(dec.decode((await read)?.payload)).toBe("0.1");

	hooks.abortGroup(rest, new StreamError(StreamCode.Old));
	await expect(group.readFrame()).rejects.toMatchObject({ code: StreamCode.Old });
	expect(asked).toEqual([0n]);

	sub.close();
	front.consumer.close();
	a.close();
});

test("a fetched replacement from a non-OLD failure stands on its stale reset", async () => {
	const { clock } = manual();
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	hooks.judgeUnder(ta.producer, 0);
	const arriving = ta.write(0n, 1, false);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: Duration.millis(10_000) } }));
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	await clock.advance(Duration.ZERO);
	const group = defined(sub.tryRecvGroup());
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");

	hooks.judgeUnder(tb.producer, 0);
	const requests = tb.producer.requests();
	front.serve(b.consume());
	await clock.advance(Duration.ZERO);
	hooks.abortGroup(arriving, new StreamError(StreamCode.Cancel));
	const read = group.readFrame();
	expect(await isPending(read)).toBe(true);
	const fill = defined(await requests.requestedFill());
	const replacement = defined(fill.accept(0n));
	for (const frame of ["0.0", "0.1"].slice(fill.frameStart(0n)))
		replacement.writeFrame({ payload: enc.encode(frame), timestamp: Timestamp.unscaled(0n) });
	fill.close();
	expect(dec.decode((await read)?.payload)).toBe("0.1");

	hooks.abortGroup(replacement, new StreamError(StreamCode.Old));
	await expect(group.readFrame()).rejects.toMatchObject({ code: StreamCode.Old });
	expect(await isPending(requests.requestedFill())).toBe(true);
	requests.close();
});

test("the next route's stale drop is judged for itself after a fill", async () => {
	const { clock } = manual();
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	hooks.judgeUnder(ta.producer, 0);
	const arriving = ta.write(0n, 1, false);
	const first = ta.producer.requests();
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: Duration.millis(10_000) } }));
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	await clock.advance(Duration.ZERO);
	const group = defined(sub.tryRecvGroup());
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");

	// The first route's fill continues the group its live feed gave up.
	hooks.abortGroup(arriving, new StreamError(StreamCode.Old));
	const read = group.readFrame();
	expect(await isPending(read)).toBe(true);
	const fill = defined(await first.requestedFill());
	const filled = defined(fill.accept(0n));
	for (const frame of ["0.0", "0.1"].slice(fill.frameStart(0n)))
		filled.writeFrame({ payload: enc.encode(frame), timestamp: Timestamp.unscaled(0n) });
	fill.close();
	expect(dec.decode((await read)?.payload)).toBe("0.1");

	// The next route dropped the group under a narrower budget than the reader's.
	hooks.judgeUnder(tb.producer, 0);
	hooks.dropTrackGroups(tb.producer, 0n, 1n, staleHole(0));
	const requests = tb.producer.requests();
	front.serve(b.consume());
	await clock.advance(Duration.ZERO);
	hooks.abortGroup(filled, new StreamError(StreamCode.Cancel));
	const rest = group.readFrame();
	expect(await isPending(rest)).toBe(true);
	const again = defined(await requests.requestedFill());
	const last = defined(again.accept(0n));
	for (const frame of ["0.0", "0.1", "0.2"].slice(again.frameStart(0n)))
		last.writeFrame({ payload: enc.encode(frame), timestamp: Timestamp.unscaled(0n) });
	last.finish();
	again.close();
	expect(dec.decode((await rest)?.payload)).toBe("0.2");
	first.close();
	requests.close();
});

test("a live copy that answers the fetch asks on its stale reset", async () => {
	const { clock } = manual();
	const front = new Front();
	const a = new BroadcastProducer();
	const ta = copy(a);
	hooks.judgeUnder(ta.producer, 0);
	const arriving = ta.write(0n, 1, false);
	const requests = ta.producer.requests();
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: Duration.millis(10_000) } }));
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
	});
	await clock.advance(Duration.ZERO);
	const group = defined(sub.tryRecvGroup());
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
	hooks.abortGroup(arriving, new StreamError(StreamCode.Old));
	const read = group.readFrame();
	expect(await isPending(read)).toBe(true);
	defined(await requests.requestedFill());
	const live = ta.write(0n, 2, false);
	expect(dec.decode((await read)?.payload)).toBe("0.1");
	hooks.abortGroup(live, new StreamError(StreamCode.Old));
	const rest = group.readFrame();
	expect(await isPending(rest)).toBe(true);
	expect(await isPending(requests.requestedFill())).toBe(false);
	requests.close();
});

test("a live replacement from another route asks on its stale reset", async () => {
	const { clock } = manual();
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	hooks.judgeUnder(ta.producer, 0);
	const arriving = ta.write(0n, 1, false);
	front.serve(a.consume());
	const sub = front.consumer
		.track("seq")
		.subscribe(withMax({ delay: { max: Duration.millis(10_000) }, ranges: [{ start: 0n, end: 1n }] }));
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	await clock.advance(Duration.ZERO);
	const group = defined(sub.tryRecvGroup());
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");

	hooks.judgeUnder(tb.producer, 0);
	const requests = tb.producer.requests();
	front.serve(b.consume());
	await clock.advance(Duration.ZERO);
	hooks.abortGroup(arriving, new StreamError(StreamCode.Old));
	const read = group.readFrame();
	expect(await isPending(read)).toBe(true);
	const replacement = tb.write(0n, 2, false);
	await clock.advance(Duration.ZERO);
	await clock.advance(Duration.ZERO);
	expect(dec.decode((await read)?.payload)).toBe("0.1");

	tb.write(1n);
	hooks.abortGroup(replacement, new StreamError(StreamCode.Old));
	const rest = group.readFrame();
	expect(await isPending(rest)).toBe(true);
	const fill = defined(await requests.requestedFill());
	const fetched = defined(fill.accept(0n));
	for (const frame of ["0.0", "0.1", "0.2"].slice(fill.frameStart(0n)))
		fetched.writeFrame({ payload: enc.encode(frame), timestamp: Timestamp.unscaled(0n) });
	fetched.finish();
	fill.close();
	expect(dec.decode((await rest)?.payload)).toBe("0.2");
	expect(await group.readFrame()).toBeUndefined();
	requests.close();
});

for (const fetched of [false, true]) {
	test(`a verdict ends a ${fetched ? "fetched" : "read"} group once, never asking its own route again`, async () => {
		const front = new Front();
		const a = new BroadcastProducer();
		const stalled = copy(a).write(0n, 1, false);
		const malformed = new StreamError(StreamCode.MalformedTrack);
		// Once the group is read, a hostile route answers every fetch with a copy that fails the
		// same way.
		let hostile = false;
		const { route, asked } = counted(a, (key) => {
			if (!hostile) return undefined;
			const copy = new GroupProducer(key);
			copy.writeFrame({ payload: enc.encode(`${key}.0`), timestamp: Timestamp.unscaled(copy.start) });
			void yieldNow().then(() => hooks.abortGroup(copy, malformed));
			return copy.consume();
		});
		const sub = front.consumer.track("seq").subscribe();
		front.serve(route);
		const group = fetched ? await front.consumer.track("seq").fetchGroup(0n) : sub.tryRecvGroup();
		if (!group) throw new Error("expected group 0");
		expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
		asked.length = 0;
		hostile = true;

		hooks.abortGroup(stalled, malformed);
		await expect(group.readFrame()).rejects.toBe(malformed);
		await settle();
		expect(asked).toEqual([]);

		sub.close();
		front.consumer.close();
		a.close();
	});
}

test("a verdict every route repeats moves to the newer route once, then ends the group", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const stalled = copy(a).write(0n, 1, false);
	const repeat = copy(b).write(0n, 1, false);
	const malformed = new StreamError(StreamCode.MalformedTrack);
	const routeA = counted(a);
	const routeB = counted(b);
	front.serve(routeA.route);
	const sub = front.consumer.track("seq").subscribe();
	const group = sub.tryRecvGroup();
	if (!group) throw new Error("expected group 0");
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");

	front.serve(routeB.route);
	await settle();
	hooks.abortGroup(stalled, malformed);
	const read = group.readFrame();
	expect(await isPending(read)).toBe(true);
	hooks.abortGroup(repeat, malformed);
	await expect(read).rejects.toBe(malformed);
	await expect(group.readFrame()).rejects.toBe(malformed);
	expect([routeA.asked, routeB.asked]).toEqual([[], []]);

	sub.close();
	front.consumer.close();
	a.close();
	b.close();
});

test("a route whose IETF session closed before subscribing moves the track to the next route", async () => {
	// The session went away: it has no request ID left to spend.
	const session = { nextRequestId: async () => undefined } as unknown as IetfSession;
	const front = new Front();
	const b = new BroadcastProducer();
	const tb = copy(b);
	front.serve(new IetfSubscriber({ session }).consume(path));
	const sub = front.consumer.track("seq").subscribe();
	await settle();

	front.serve(b.consume());
	await settle();
	tb.write(0n);
	expect(drain(sub)).toEqual([0n]);

	sub.close();
	front.consumer.close();
	b.close();
});

test("routed metadata receives a refusal without polling a group cursor", async () => {
	const { clock } = manual();
	const origin = new Producer();
	defer(() => origin.close());
	origin.route(Path.from("missing-track"));
	for (const request of [origin.request(Path.from("missing-track")), origin.follow(Path.from("missing-track"))]) {
		const broadcast = request.active.peek();
		if (!broadcast) throw new Error("local broadcast missing");
		const subscriber = broadcast.track("absent").subscribe();
		let outcome: unknown;
		void subscriber.info().then(
			() => {
				outcome = "accepted";
			},
			(error) => {
				outcome = error;
			},
		);
		await clock.advance(Duration.ZERO);
		expect(outcome).toBeInstanceOf(NotFound);
		// Nothing publishes the name, which the refusal says without reading the error.
		expect(hooks.trackAbsent(subscriber)).toBe(true);
		subscriber.close();
		request.close();
	}
});

test("a group failed before handout on an inner front starts on the outer front's next route", async () => {
	const inner = new Front();
	const outer = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	inner.serve(a.consume());
	outer.serve(inner.consumer);
	const sub = outer.consumer.track("seq").subscribe();
	const failed = ta.write(0n, 1, false);
	// The outer front switches routes before the reader takes the group: the inner front has
	// no other route, so only the outer one may continue it.
	outer.serve(b.consume());
	hooks.abortGroup(failed, new StreamError(StreamCode.app(6), { message: "cut" }));
	await settle();
	expect(sub.tryRecvGroup()).toBeUndefined();
	const pendingGroup = sub.recvGroup();
	tb.write(0n, 2);
	const group = defined(await pendingGroup);
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.1");
	expect(await group.closed).toBeNull();

	sub.close();
	outer.consumer.close();
	inner.consumer.close();
	a.close();
	b.close();
});

// Mirrors `a_routed_reader_places_a_range_past_one_still_waiting` in rs/moq-net/src/model/resume/test.rs:
// a range the copy placed is placed on the reader too while an earlier one still waits on a time
// start, so a publisher names its start.
test("a routed reader places a range past one still waiting", async () => {
	const a = new BroadcastProducer();
	const ta = copy(a);
	hooks.receiveTrack(ta.producer);
	const front = new Front();
	front.serve(a.consume());
	ta.write(64n);
	const sub = front.consumer
		.track("seq")
		.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 66n }, { start: 64n }] }));
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
	});
	await settle();
	const resolved = hooks.servingResolved(sub);
	expect(resolved[0]).toBeUndefined();
	expect(resolved[1]?.start).toBe(64n);
});

// Mirrors `an_ended_copy_leaves_a_time_start_to_the_serving_copy` in rs/moq-net/src/model/resume/test.rs:
// a copy that failed holds nothing past its last group, so it reaches a time start past that group
// back to its oldest. The copy continuing the track places it where the track holds it.
test("a failed copy leaves a time start to the serving copy", async () => {
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	hooks.receiveTrack(ta.producer);
	hooks.receiveTrack(tb.producer);
	const front = new Front();
	front.serve(a.consume());
	ta.write(64n);
	const waiting = front.consumer.track("seq").subscribe(withMax({ delay: { max: null }, ranges: [{ start: 66n }] }));
	defer(() => {
		waiting.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	const read: bigint[] = [];
	const reading = (async () => {
		for (let group = await waiting.recvGroup(); group; group = await waiting.recvGroup()) {
			read.push(group.start);
			group.close();
			if (read.length === 2) return;
		}
	})();
	await settle();
	// The source fails before the group holding the start arrives.
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
	await settle();
	expect(read).toEqual([]);
	// Nor does the reader report a start the failed copy placed.
	expect(hooks.servingResolved(waiting)[0]).toBeUndefined();
	expect(hooks.servingStarts(waiting, 0n)[0]).toBeUndefined();
	front.serve(b.consume());
	await settle();
	// Fetched ahead of the live feed's 66.
	tb.write(67n);
	tb.write(66n);
	await reading;
	expect(read.sort()).toEqual([66n, 67n]);
	expect(hooks.servingResolved(waiting)[0]?.start).toBe(66n);
});

// A range from the oldest group needs no copy to place it, so a failed copy's buffered group goes
// out without waiting for a replacement, as the Rust reader's window starting unheld places it.
test("a failed copy hands out its buffered group under ranges no copy places", async () => {
	const a = new BroadcastProducer();
	const ta = copy(a);
	hooks.receiveTrack(ta.producer);
	const front = new Front();
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: null } }));
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
	});
	ta.write(64n);
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
	await settle();
	const group = sub.tryRecvGroup();
	expect(group?.start).toBe(64n);
	group?.close();
});

// A failed copy holding a group back for a placement still reports its failure: a route still
// serving is asked afresh, and that copy places the start, rather than the read waiting on a copy
// that can deliver nothing more. It got a group, so its route did not refuse the track.
test("failed copies holding groups back are each subscribed afresh", async () => {
	const { a, active, close } = await setup();
	const ta = copy(a);
	hooks.receiveTrack(ta.producer);
	ta.write(64n);
	const sub = active.track("seq").subscribe(withMax({ delay: { max: null }, ranges: [{ start: 66n }] }));
	const read: bigint[] = [];
	const poll = async () => {
		for (let attempt = 0; attempt < 10 && read.length < 2; attempt++) {
			await settle();
			for (let group = sub.tryRecvGroup(); group; group = sub.tryRecvGroup()) {
				read.push(group.start);
				group.close();
			}
		}
	};
	await poll();
	expect(read).toEqual([]);

	hooks.abortTrack(ta.producer, new StreamError(StreamCode.Internal));
	const retry = copy(a);
	hooks.receiveTrack(retry.producer);
	retry.write(65n);
	await poll();
	expect(read).toEqual([]);

	hooks.abortTrack(retry.producer, new StreamError(StreamCode.Internal));
	const again = copy(a);
	hooks.receiveTrack(again.producer);
	again.write(66n);
	again.write(67n);
	await poll();
	expect(read).toEqual([67n, 66n]);
	expect(sub.closed.peek()).toBeUndefined();

	sub.close();
	close();
});

// Mirrors the Rust `a_time_end_between_groups_ends_an_ordered_read_at_the_next` integration test,
// through a front serving the publisher's own track: its copy passes on what that publisher created.
test("a time end between two groups ends an ordered read through a front at the next", async () => {
	const front = new Front();
	const source = new BroadcastProducer();
	const handle = source.consume();
	front.serve(handle);
	const track = copy(source);
	for (const key of [1000n, 2000n, 3000n]) track.write(key);
	const between = withMax({
		ranges: [{ start: 1500n, end: 1999n }],
		delay: { max: Duration.millis(3_600_000) },
	});
	const ordered = front.consumer.track("seq").subscribe(between).ordered();
	expect((await ordered.nextGroup())?.start).toBe(1000n);
	expect(await ordered.nextGroup()).toBeUndefined();
	// An arrival read waits: the publisher may still create 1500.
	const arrival = front.consumer.track("seq").subscribe(between);
	expect((await arrival.recvGroup())?.start).toBe(1000n);
	const waiting = arrival.recvGroup();
	expect(await isPending(waiting)).toBe(true);
	// The ended ordered read passed its range: a group created there now is late.
	track.write(1500n);
	expect(await ordered.nextGroup()).toBeUndefined();
	expect((await waiting)?.start).toBe(1500n);
	ordered.close();
	arrival.close();
	front.consumer.close();
	handle.close();
	source.close();
});

// An ordered read through a front that ends past a group its copy gave up, as one missing its head
// with no fill to ask, returns that gap before the end.
test("an ordered read through a front returns the gap its copy gave up before ending", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const ta = defined(a.createTrack("seq", { maxAge: null }));
	const tail = hooks.receiveGroup(ta, { start: 0n, offset: 1 });
	tail.writeFrame({ payload: enc.encode("0.1"), timestamp: Timestamp.unscaled(0n) });
	tail.finish();
	const past = hooks.createEmpty(ta, 2n);
	past.writeFrame({ payload: enc.encode("2.0"), timestamp: Timestamp.unscaled(2n) });
	past.finish();
	front.serve(a.consume());
	const ordered = front.consumer
		.track("seq")
		.subscribe(withMax({ delay: { max: null }, ranges: [{ start: 0n, end: 1n }] }))
		.ordered();
	defer(() => {
		ordered.close();
		front.consumer.close();
		a.close();
	});
	expect(await ordered.nextItem()).toMatchObject({ kind: "gap", start: 0n, end: 1n });
	expect(await ordered.nextItem()).toBeUndefined();
});

// A routed reader knows a whole group's span from its serving copy, as the Rust
// `Subscriber::span_end` asks it, so a publisher reading through it names none of the starts
// inside the span.
test("a routed reader reports its serving copy's whole group spans", async () => {
	const { clock } = manual();
	const front = new Front();
	const source = new BroadcastProducer();
	const handle = source.consume();
	const producer = defined(source.createTrack("seq", { ...INFO, timescale: Timescale.MILLI }));
	const group = hooks.createEmpty(producer, 3n);
	group.writeFrame({ payload: enc.encode("x"), timestamp: Timestamp.fromMillis(3) });
	group.finishAt(10n);
	front.serve(handle);
	const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
	defer(() => {
		sub.close();
		front.consumer.close();
		handle.close();
		source.close();
	});
	await clock.advance(Duration.ZERO);
	expect(sub.tryRecvGroup()?.start).toBe(3n);
	expect(hooks.wholeEnd(sub, 3n)).toBe(10n);
	expect(hooks.wholeAround(sub, 5n)).toEqual({ start: 3n, end: 10n });
	expect(hooks.wholeAround(sub, 10n)).toBeUndefined();
});

test("a front reports the kinds and datagram metadata of the source serving it", () => {
	const front = new Front();
	const source = new BroadcastProducer();
	const handle = source.consume();
	defer(() => {
		front.consumer.close();
		handle.close();
		source.close();
	});
	const view = wireOf(front.consumer);
	const meta = wireOf(front.consumer).meta?.();
	expect([view.distinguishesKinds, view.localDatagrams, meta?.distinguishesKinds]).toEqual([false, false, false]);
	// A local source keeps both kinds apart and takes its datagram metadata from the application,
	// which a handle made before it served still reads.
	front.serve(handle);
	expect([view.distinguishesKinds, view.localDatagrams, meta?.distinguishesKinds]).toEqual([true, true, true]);
});

// A front reader on a sparse live track settles each handed-out group on its copy so `reported`
// coalesces with declared skips into O(1) runs on both the copy and logical records.
test("a sparse live track through a front keeps reported runs bounded", async () => {
	const { clock } = manual();
	const front = new Front();
	const source = new BroadcastProducer();
	const handle = source.consume();
	const producer = defined(source.createTrack("sparse", { ...INFO, timescale: Timescale.MILLI, maxAge: null }));
	hooks.startsAtKeys(producer);
	front.serve(handle);
	const sub = front.consumer.track("sparse").subscribe(withMax({ delay: { max: Duration.millis(200) } }));
	const wire = hooks.wire(sub);
	defer(() => {
		sub.close();
		front.consumer.close();
		handle.close();
		source.close();
	});
	await clock.advance(Duration.ZERO);
	const spacing = 17n;
	const base = 1_000_003n;
	for (let n = 0n; n < 300n; n++) {
		const key = base + n * spacing;
		const group = producer.appendGroup({
			payload: enc.encode("x"),
			timestamp: Timestamp.fromMillis(Number(key)),
		});
		group.finishAt(key + spacing);
		hooks.skipTrackGroups(producer, key + 1n, key + spacing);
		await clock.advance(Duration.millis(Number(spacing)));
		const got = sub.tryRecvGroup();
		expect(got?.start).toBe(key);
		got?.close();
		wire.tell(key, key + 1n);
		while (hooks.tryDrop(sub)) {}
		expect(hooks.reportedRuns(sub)).toBeLessThanOrEqual(2);
	}
	expect(hooks.deliveredRuns(sub)).toBeLessThanOrEqual(20);
});

/** Every group readable now, then every skip the drop poll reports, lowest first. */
function drainSkips(sub: track.Subscriber): [bigint, bigint][] {
	drain(sub);
	const skips: [bigint, bigint][] = [];
	for (let drop = hooks.tryDrop(sub); drop; drop = hooks.tryDrop(sub)) {
		if (drop.reason === "skip") skips.push([drop.start, drop.end]);
	}
	return skips.sort((x, y) => (x[0] < y[0] ? -1 : x[0] > y[0] ? 1 : 0));
}

// A lowered start owes a front's reader the skips it kept from a copy it let go, which the serving
// copy never learned, as its skip poll would report them. Mirrors the Rust
// `a_lowered_start_owes_a_let_go_copys_skips`.
test("a lowered start owes a let-go copy's skips", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	hooks.skipTrackGroups(ta.producer, 0n, 3n);
	front.serve(b.consume());
	tb.write(3n);
	await settle();
	expect(drain(sub)).toEqual([3n]);
	const skipped = settledDrops(sub, 0n, 3n)
		.filter((run) => run.reason === "skip")
		.map(({ start, end }) => [start, end]);
	expect(skipped).toEqual([[0n, 3n]]);
});

// A lowered start owes a front's reader a skip it kept that lies inside the serving copy's route
// failure: the failure is no verdict, so passing it never steps over the skip. Mirrors the Rust
// `a_lowered_start_owes_a_kept_skip_inside_a_route_failure`.
test("a lowered start owes a kept skip inside a route failure", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	hooks.skipTrackGroups(ta.producer, 2n, 3n);
	front.serve(b.consume());
	tb.write(5n);
	await settle();
	expect(drain(sub)).toEqual([5n]);
	hooks.loseTrackGroups(tb.producer, 1n, 5n);
	const skipped = settledDrops(sub, 0n, 5n)
		.filter((run) => run.reason === "skip")
		.map(({ start, end }) => [start, end]);
	expect(skipped).toEqual([[2n, 3n]]);
});

// A lowered start owes a front's reader a skip it kept whole, one run, though the serving copy's route
// failures lie inside it: what the skip settles covers their keys too. Mirrors the Rust
// `a_lowered_start_owes_a_kept_skip_whole_across_route_failures`.
test("a lowered start owes a kept skip whole across route failures", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	hooks.skipTrackGroups(ta.producer, 0n, 10n);
	front.serve(b.consume());
	tb.write(10n);
	await settle();
	expect(drain(sub)).toEqual([10n]);
	hooks.loseTrackGroups(tb.producer, 2n, 3n);
	hooks.loseTrackGroups(tb.producer, 5n, 6n);
	const settled = settledDrops(sub, 0n, 10n).map(({ start, end }) => [start, end]);
	expect(settled).toEqual([[0n, 10n]]);
});

// A lowered start walks the many skips a front's reader kept, one lookup each, rather than copying
// every one left at each step. Mirrors the Rust `a_lowered_start_walks_kept_skips_among_unsettled_verdicts`.
test("a lowered start walks many kept skips", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
	const skips = 20_000n;
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	for (let key = 0n; key < 2n * skips; key += 2n) hooks.skipTrackGroups(ta.producer, key, key + 1n);
	front.serve(b.consume());
	tb.write(2n * skips);
	await settle();
	expect(drain(sub)).toEqual([2n * skips]);
	expect(BigInt(settledDrops(sub, 0n, 2n * skips).length)).toBe(skips);
});

// A lowered start waits on a front no route serves yet rather than taking its silence as no drop:
// the stretch is named once a route serves. Mirrors the Rust
// `a_lowered_start_waits_on_a_route_yet_to_answer`.
test("a lowered start waits on a route yet to serve", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const ta = copy(a);
	const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
	});
	await settle();
	expect(hooks.nextSettledDrop(sub, 1n, 2n)).toBe("pending");
	front.serve(a.consume());
	hooks.dropTrackGroups(ta.producer, 1n, 2n, { reason: "drop" });
	await settle();
	const settled = settledDrops(sub, 1n, 2n).map(({ start, end }) => [start, end]);
	expect(settled).toEqual([[1n, 2n]]);
});

function floorSwitch(nested = false) {
	const front = new Front();
	const source = (inner?: Front) => {
		const broadcast = new BroadcastProducer();
		defer(() => broadcast.close());
		const track = copy(broadcast);
		if (inner) {
			defer(() => inner.consumer.close());
			inner.serve(broadcast.consume());
		}
		return { ...track, serve: () => front.serve(inner?.consumer ?? broadcast.consume()) };
	};
	const a = source();
	const b = source(nested ? new Front() : undefined);
	const c = source();
	defer(() => front.consumer.close());
	const read = () => {
		const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
		defer(() => sub.close());
		return sub;
	};
	a.serve();
	a.write(0n);
	a.write(6n);
	b.write(6n);
	return { a, b, c, read };
}

for (const nested of [false, true]) {
	test(`floor skips wake the remaining reader on the live ${nested ? "nested" : "plain"} copy`, async () => {
		const { b, read } = floorSwitch(nested);
		const first = read();
		const other = read();
		await settle();
		for (const reader of [first, other]) expect(drain(reader).sort()).toEqual([0n, 6n]);
		b.serve();
		await settle();
		hooks.skipTrackGroups(b.producer, 1n, 3n);
		for (const reader of [first, other])
			expect(hooks.tryDrop(reader)).toMatchObject({ reason: "skip", start: 1n, end: 3n });
		first.close();
		await settle();
		expect(hooks.tryDrop(other)).toBeUndefined();
		let woke = false;
		const dispose = hooks.groupChanged(other, () => {
			woke = true;
		});
		defer(dispose);
		hooks.skipTrackGroups(b.producer, 4n, 6n);
		await settle();
		expect(woke).toBe(true);
		expect(hooks.tryDrop(other)).toMatchObject({ reason: "skip", start: 4n, end: 6n });
	});
}

test("floor skips follow the larger boundary on the same generation", async () => {
	const { a, b, c, read } = floorSwitch();
	const high = read();
	await settle();
	const held = defined(high.tryRecvGroup());
	defer(() => held.close());
	b.serve();
	await settle();
	const low = read();
	await settle();
	expect(drain(low)).toEqual([6n]);
	a.write(10n);
	c.write(10n);
	hooks.skipTrackGroups(c.producer, 1n, 3n);
	hooks.skipTrackGroups(c.producer, 7n, 9n);
	c.serve();
	await settle();
	expect(hooks.tryDrop(low)).toMatchObject({ reason: "skip", start: 1n, end: 3n });
	expect(hooks.tryDrop(high)).toMatchObject({ reason: "skip", start: 1n, end: 3n });
	expect(hooks.tryDrop(high)).toMatchObject({ reason: "skip", start: 7n, end: 9n });
});

test("floor skips reach a promoted fill", async () => {
	const { b, c, read } = floorSwitch();
	const sub = read();
	await settle();
	expect(drain(sub).sort()).toEqual([0n, 6n]);
	b.serve();
	await settle();
	expect(drain(sub)).toEqual([]);
	c.write(7n);
	c.serve();
	await settle();
	expect(drain(sub)).toEqual([7n]);
	b.serve();
	await settle();
	hooks.skipTrackGroups(b.producer, 1n, 3n);
	expect(hooks.tryDrop(sub)).toMatchObject({ reason: "skip", start: 1n, end: 3n });
});

/**
 * A reader that read a copy's groups around a skip that copy's publisher declared is told of that
 * skip after the front switched routes, as a reader of the copy alone is. Mirrors the Rust
 * `a_skip_on_a_replaced_copy_reaches_its_reader`.
 */
test("a skip on a replaced copy reaches its reader", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	ta.write(0n);
	hooks.skipTrackGroups(ta.producer, 1n, 3n);
	ta.write(3n);
	await settle();
	expect(drain(sub).sort()).toEqual([0n, 3n]);
	tb.write(3n);
	hooks.skipTrackGroups(tb.producer, 4n, 6n);
	tb.write(6n);
	front.serve(b.consume());
	await settle();
	tb.producer.finishAt({ group: 7n, frame: 0 });
	await settle();
	expect(drainSkips(sub)).toContainEqual([1n, 3n]);
});

/**
 * A lite publisher, which reads a front's drops through its group reads, forwards the skips a
 * replaced copy declared rather than naming those groups not found. Mirrors the Rust
 * `lite07_a_front_forwards_a_replaced_copys_skips`.
 */
test("a publisher's read of a front reports a replaced copy's skips", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	ta.write(0n);
	hooks.skipTrackGroups(ta.producer, 1n, 3n);
	ta.write(3n);
	await settle();
	tb.write(3n);
	tb.write(4n);
	front.serve(b.consume());
	await settle();
	tb.producer.finishAt({ group: 5n, frame: 0 });
	await settle();
	const skips: [bigint, bigint][] = [];
	for (let recv = hooks.tryRecvGroup(sub, true); recv.kind !== "done" && recv.kind !== "idle"; ) {
		if (recv.kind === "drop" && recv.reason === "skip") skips.push([recv.start, recv.end]);
		recv = hooks.tryRecvGroup(sub, true);
	}
	expect(skips).toContainEqual([1n, 3n]);
});

/**
 * A skip a replaced copy declares while it drains, kept as the publisher's last read lets go of
 * that copy, goes out before that read reports the end.
 */
test("a publisher's last read of a front reports a skip kept on its way to the end", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
	const read = (): [bigint, bigint][] => {
		const skips: [bigint, bigint][] = [];
		for (let recv = hooks.tryRecvGroup(sub, true); recv.kind !== "done" && recv.kind !== "idle"; ) {
			if (recv.kind === "drop" && recv.reason === "skip") skips.push([recv.start, recv.end]);
			if (recv.kind === "group") recv.group.close();
			recv = hooks.tryRecvGroup(sub, true);
		}
		return skips;
	};
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	ta.write(0n);
	await settle();
	read();
	tb.write(0n);
	front.serve(b.consume());
	await settle();
	hooks.skipTrackGroups(ta.producer, 1n, 4n);
	ta.producer.finishAt({ group: 4n, frame: 0 });
	tb.write(4n);
	tb.producer.finishAt({ group: 5n, frame: 0 });
	await settle();
	expect(read()).toContainEqual([1n, 4n]);
});

/**
 * A reader joining after a switch is told of the skips the copy before it declared, which the copy
 * it reads never heard of. Mirrors the Rust
 * `a_reader_joining_after_a_switch_reports_the_replaced_copys_skips`.
 */
test("a reader joining after a switch reports the replaced copy's skips", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const first = front.consumer.track("seq").subscribe({ ranges: [{}] });
	let late: track.Subscriber | undefined;
	defer(() => {
		late?.close();
		first.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	ta.write(0n);
	hooks.skipTrackGroups(ta.producer, 1n, 3n);
	ta.write(3n);
	await settle();
	drain(first);
	tb.write(3n);
	tb.write(4n);
	front.serve(b.consume());
	await settle();
	late = front.consumer.track("seq").subscribe({ ranges: [{}] });
	await settle();
	expect(late.isSkipped(1n, 3n)).toBe(true);
	expect(hooks.skippedBelow(late, 3n)).toBe(2n);
	expect(drainSkips(late)).toContainEqual([1n, 3n]);
});

/**
 * A replaced copy's skips count whole, not only under the bound the switch put on it, and one it
 * learns of after the switch counts once it is let go. Mirrors the Rust
 * `a_replaced_copys_skip_past_its_cap_reaches_its_reader`.
 */
test("a replaced copy's skip past its cap reaches its reader", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	front.serve(a.consume());
	const sub = front.consumer.track("seq").subscribe({ ranges: [{}] });
	defer(() => {
		sub.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	ta.write(0n);
	await settle();
	expect(drain(sub)).toEqual([0n]);
	tb.write(0n);
	front.serve(b.consume());
	await settle();
	hooks.skipTrackGroups(ta.producer, 1n, 4n);
	ta.producer.finishAt({ group: 4n, frame: 0 });
	tb.write(4n);
	tb.producer.finishAt({ group: 5n, frame: 0 });
	await settle();
	expect(drainSkips(sub)).toContainEqual([1n, 4n]);
});

/**
 * A front reading another front's logical track answers from the skips the inner front kept. Mirrors
 * the Rust `a_nested_front_answers_from_the_inner_fronts_kept_skips`.
 */
test("a nested front answers from the inner front's kept skips", async () => {
	const inner = new Front();
	const outer = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const ta = copy(a);
	const tb = copy(b);
	inner.serve(a.consume());
	outer.serve(inner.consumer);
	const sub = outer.consumer.track("seq").subscribe({ ranges: [{}] });
	defer(() => {
		sub.close();
		outer.consumer.close();
		inner.consumer.close();
		a.close();
		b.close();
	});
	ta.write(0n);
	hooks.skipTrackGroups(ta.producer, 1n, 3n);
	ta.write(3n);
	await settle();
	drain(sub);
	tb.write(3n);
	tb.write(4n);
	inner.serve(b.consume());
	await settle();
	hooks.abortTrack(ta.producer, new StreamError(StreamCode.SessionClosed));
	await settle();
	expect(sub.isSkipped(1n, 3n)).toBe(true);
	expect(hooks.skippedBelow(sub, 3n)).toBe(2n);
	expect(hooks.skippedIn(sub, 0n, 5n)).toEqual([{ start: 1n, end: 3n }]);
});

// Mirrors `a_superseded_claims_refusal_ends_the_track` in rs/moq-net/src/model/front/tests.rs: a lite-07
// claim whose identity lost the path refusing a copy that delivered nothing ends the track,
// whichever is learned first, rather than ask the claim again. A claim whose identity still wins,
// another route's refusal, and a copy that delivered first wait for the table and ask again.
for (const { name, claim, lost, delivered } of [
	{ name: "the loss learned after the refusal", claim: true, lost: "after", delivered: false },
	{ name: "the loss learned before the refusal", claim: true, lost: "before", delivered: false },
	{ name: "a claim whose identity still wins", claim: true, lost: "never", delivered: false },
	{ name: "a route that is no claim", claim: false, lost: "after", delivered: false },
	{ name: "a copy that delivered first", claim: true, lost: "after", delivered: true },
] as const) {
	const ends = claim && lost !== "never" && !delivered;
	test(`an unroutable refusal ${ends ? "ends the track" : "waits for the table"}: ${name}`, async () => {
		let superseded = lost === "before";
		const front = new Front(() => superseded);
		const a = new BroadcastProducer();
		front.serve(a.consume(), false, claim);
		const first = copy(a);
		const sub = front.consumer.track("seq").subscribe();
		if (delivered) {
			first.write(0n);
			await settle();
			expect(drain(sub)).toEqual([0n]);
		}

		const unroutable = expect.objectContaining({ code: StreamCode.Unroutable });
		hooks.abortTrack(first.producer, new StreamError(StreamCode.Unroutable));
		await settle();
		if (lost === "before" && ends) {
			// The loss already learned, the refusal stands at once.
			expect(() => sub.tryRecvGroup()).toThrow(unroutable);
		} else {
			// The read strands on the refusal, until the table moves.
			expect(sub.tryRecvGroup()).toBeUndefined();
			if (lost === "after") superseded = true;
			const second = copy(a);
			second.write(1n);
			front.moved();
			await settle();
			await settle();
			if (ends) expect(() => sub.tryRecvGroup()).toThrow(unroutable);
			else expect(drain(sub)).toEqual([1n]);
		}

		sub.close();
		front.consumer.close();
		a.close();
	});
}

test("Ordered.nextSkip follows front route switches including late skips", async () => {
	const front = new Front();
	const [a, b] = [new BroadcastProducer(), new BroadcastProducer()];
	const ta = copy(a);
	const tb = copy(b);
	hooks.receiveTrack(ta.producer);
	hooks.receiveTrack(tb.producer);
	const reqA = ta.producer.requests();
	const reqB = tb.producer.requests();
	front.serve(a.consume());

	const ordered = front.consumer
		.track("seq")
		.subscribe({ ranges: [{ order: "ascending" }] })
		.ordered();
	await settle();

	ta.write(0n);
	reqA.skipGroups(1n, 4n);
	ta.write(4n);
	expect(await ordered.nextSkip()).toEqual({ start: 1n, end: 4n });
	expect((await ordered.nextGroup())?.start).toBe(0n);
	expect((await ordered.nextGroup())?.start).toBe(4n);

	front.serve(b.consume());
	await settle();
	const next = ordered.nextSkip();
	reqB.skipGroups(5n, 8n);
	tb.write(8n);
	expect(await next).toEqual({ start: 5n, end: 8n });

	// Late skip below cursor on route B still arrives.
	const late = ordered.nextSkip();
	reqB.skipGroups(0n, 1n);
	expect(await late).toEqual({ start: 0n, end: 1n });

	reqA.close();
	reqB.close();
	ta.producer.close();
	tb.producer.close();
	front.conclude();
	expect(await ordered.nextSkip()).toBeUndefined();
	front.consumer.close();
	a.close();
	b.close();
});

for (const fetched of [false, true]) {
	test(`a preempted ${fetched ? "fetch" : "subscription"} recovers twice despite frame progress`, async () => {
		const front = new Front();
		const a = new BroadcastProducer();
		let arriving = copy(a).write(0n, 1, false);
		let index = 0;
		const { route, asked } = counted(a, (_, options) => {
			if (!index) return undefined;
			expect(options).toMatchObject({ priority: 7, frameStart: index });
			arriving = new GroupProducer(0n);
			hooks.startGroup(arriving, index);
			arriving.writeFrame({ payload: enc.encode(`0.${index}`), timestamp: Timestamp.unscaled(0n) });
			return arriving.consume();
		});
		front.serve(route);
		const remote = front.consumer.track("seq");
		const sub = remote.subscribe({ ranges: [{ start: 0n, end: 0n, priority: 7 }] });
		const group = fetched ? await remote.fetchGroup(0n, { priority: 7 }) : sub.tryRecvGroup();
		if (!group) throw new Error("expected group 0");
		asked.length = 0;
		for (const code of [StreamCode.TooFarBehind, StreamCode.DeliveryTimeout, StreamCode.Evicted]) {
			expect(dec.decode((await group.readFrame())?.payload)).toBe(`0.${index++}`);
			hooks.abortGroup(arriving, new StreamError(code));
		}
		await expect(group.readFrame()).rejects.toMatchObject({ code: StreamCode.Evicted });
		expect(asked).toEqual([0n, 0n]);
		sub.close();
		front.consumer.close();
		a.close();
	});
}

for (const fetched of [false, true]) {
	test(`a preempted ${fetched ? "fetch" : "subscription"} survives an immediate second reset`, async () => {
		const front = new Front();
		const a = new BroadcastProducer();
		const arriving = copy(a).write(0n, 1, false);
		const { route, asked } = counted(a, () => {
			if (!recovering) return undefined;
			const next = new GroupProducer(0n);
			const consumer = next.consume();
			if (asked.length === 1) hooks.abortGroup(next, new StreamError(StreamCode.TooFarBehind));
			else {
				for (const frame of ["0.0", "0.1"])
					next.writeFrame({ payload: enc.encode(frame), timestamp: Timestamp.unscaled(0n) });
				next.finish();
			}
			return consumer;
		});
		let recovering = false;
		front.serve(route);
		const remote = front.consumer.track("seq");
		const sub = remote.subscribe({ ranges: [{ start: 0n, end: 0n }] });
		const group = fetched ? await remote.fetchGroup(0n) : defined(sub.tryRecvGroup());
		expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
		recovering = true;
		asked.length = 0;
		hooks.abortGroup(arriving, new StreamError(StreamCode.TooFarBehind));
		expect(dec.decode((await group.readFrame())?.payload)).toBe("0.1");
		expect(await group.readFrame()).toBeUndefined();
		expect(asked).toEqual([0n, 0n]);
		sub.close();
		front.consumer.close();
		a.close();
	});
}

for (const fetched of [false, true]) {
	test(`a routed ${fetched ? "fetch" : "subscription"} fills a legacy drop without waiting for a reset`, async () => {
		const front = new Front();
		const a = new BroadcastProducer();
		const source = copy(a);
		const requests = source.producer.requests();
		const arriving = source.write(0n, 1, false);
		front.serve(a.consume());
		const remote = front.consumer.track("seq");
		const sub = remote.subscribe({ ranges: [{ start: 0n, end: 0n }] });
		const group = fetched ? await remote.fetchGroup(0n) : defined(sub.tryRecvGroup());
		expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
		hooks.dropTrackGroups(source.producer, 0n, 1n, { reason: "old" });
		expect(await arriving.closed).toMatchObject({ code: StreamCode.Old });
		const read = group.readFrame();
		expect(await isPending(read)).toBe(true);
		const fill = defined(await requests.requestedFill());
		const next = defined(fill.accept(0n));
		for (const frame of ["0.0", "0.1"].slice(fill.frameStart(0n)))
			next.writeFrame({ payload: enc.encode(frame), timestamp: Timestamp.unscaled(0n) });
		next.finish();
		fill.close();
		expect(dec.decode((await read)?.payload)).toBe("0.1");
		expect(await group.readFrame()).toBeUndefined();
		requests.close();
		sub.close();
		front.consumer.close();
		a.close();
	});
}

for (const failed of [false, true]) {
	test(`metadata completion follows a replacement without consuming headers (failed: ${failed})`, async () => {
		const { a, b, active, swap, close } = await setup();
		defer(close);
		const first = copy(a).write(0n, 1, false);
		const sub = active.meta("seq").subscribe({ ranges: [{}] });
		defer(() => sub.close());
		const group = defined(await sub.recvGroup());
		defer(() => group.close());
		const finished = group.finished();
		const replacement = copy(b).write(0n, 2, false);
		defer(await swap());
		if (failed) hooks.abortGroup(first, new Error("route failed"));
		else first.finish();
		expect(await isPending(finished)).toBeTrue();
		replacement.finishAt(3n);
		expect(await finished).toBe(0);
		expect(group.end).toBe(3n);
		expect((await group.nextHeader())?.size).toBe(3);
		expect((await group.nextHeader())?.size).toBe(3);
		expect(await group.nextHeader()).toBeUndefined();
	});
}

for (const code of [StreamCode.Old, StreamCode.Evicted, StreamCode.TooFarBehind, StreamCode.DeliveryTimeout]) {
	test(`a fetched group outlives its delivery giving up (${code})`, async () => {
		const front = new Front();
		const source = new BroadcastProducer();
		const track = copy(source);
		const requests = track.producer.requests();
		const arriving = track.write(0n, 1, false);
		front.serve(source.consume());
		defer(() => {
			requests.close();
			front.consumer.close();
			source.close();
		});
		const group = await front.consumer.track("seq").fetchGroup(0n);
		expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
		hooks.abortGroup(arriving, new StreamError(code));
		const read = group.readFrame();
		expect(await isPending(read)).toBe(true);
		const fill = defined(await requests.requestedFill());
		const rest = defined(fill.accept(0n));
		for (const frame of ["0.0", "0.1"])
			rest.writeFrame({ payload: enc.encode(frame), timestamp: Timestamp.unscaled(0n) });
		fill.close();
		expect(dec.decode((await read)?.payload)).toBe("0.1");
		if (code === StreamCode.Old) {
			// The second verdict answers the fetch itself. It cannot trigger another request.
			hooks.abortGroup(rest, new StreamError(code));
			await expect(group.readFrame()).rejects.toMatchObject({ code });
		} else {
			rest.finish();
			expect(await group.readFrame()).toBeUndefined();
		}
		group.close();
	});
}

test("a fetched group a fill delivers ends on its stale reset", async () => {
	const front = new Front();
	const source = new BroadcastProducer();
	const requests = copy(source).producer.requests();
	front.serve(source.consume());
	defer(() => {
		requests.close();
		front.consumer.close();
		source.close();
	});
	const fetching = front.consumer.track("seq").fetchGroup(0n);
	const filled = defined(defined(await requests.requestedFill()).accept(0n));
	filled.writeFrame({ payload: enc.encode("0.0"), timestamp: Timestamp.unscaled(0n) });
	const group = await fetching;
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
	hooks.abortGroup(filled, new StreamError(StreamCode.Old));
	await expect(group.readFrame()).rejects.toMatchObject({ code: StreamCode.Old });
	expect(await isPending(requests.requestedFill())).toBe(true);
	group.close();
});

test("a fetched group asks past the stale reset of the next route's live copy", async () => {
	const front = new Front();
	const a = new BroadcastProducer();
	const b = new BroadcastProducer();
	const first = copy(a).write(0n, 1, false);
	const tb = copy(b);
	const live = tb.write(0n, 2, false);
	const requests = tb.producer.requests();
	front.serve(a.consume());
	defer(() => {
		requests.close();
		front.consumer.close();
		a.close();
		b.close();
	});
	const group = await front.consumer.track("seq").fetchGroup(0n);
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
	front.serve(b.consume());
	hooks.abortGroup(first, new StreamError(StreamCode.Cancel));
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.1");
	hooks.abortGroup(live, new StreamError(StreamCode.Old));
	const rest = group.readFrame();
	expect(await isPending(rest)).toBe(true);
	expect(await isPending(requests.requestedFill())).toBe(false);
	group.close();
	await rest.catch(() => {});
});

for (const [budget, asks] of [
	[1_000, true],
	[10_000, false],
] as const) {
	test(`a stale reset of a recovery asked under ${budget} ms judges only readers as narrow`, async () => {
		const { clock } = manual();
		const front = new Front();
		const a = new BroadcastProducer();
		const ta = copy(a);
		const requests = ta.producer.requests();
		const recovered = hooks.receiveGroup(ta.producer, { start: 0n, offset: 0, fill: budget });
		recovered.writeFrame({ payload: enc.encode("0.0"), timestamp: Timestamp.unscaled(0n) });
		front.serve(a.consume());
		const sub = front.consumer.track("seq").subscribe(withMax({ delay: { max: Duration.millis(10_000) } }));
		defer(() => {
			requests.close();
			sub.close();
			front.consumer.close();
			a.close();
		});
		await clock.advance(Duration.ZERO);
		const group = defined(sub.tryRecvGroup());
		expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
		hooks.abortGroup(recovered, new StreamError(StreamCode.Old));
		const rest = group.readFrame();
		if (asks) expect(await isPending(rest)).toBe(true);
		else await expect(rest).rejects.toMatchObject({ code: StreamCode.Old });
		expect(await isPending(requests.requestedFill())).toBe(!asks);
	});
}

test("a group handed out as a fill delivers it ends on its stale reset", async () => {
	const { clock } = manual();
	const front = new Front();
	const a = new BroadcastProducer();
	const ta = copy(a);
	hooks.judgeUnder(ta.producer, 0);
	const requests = ta.producer.requests();
	const filled = hooks.createFetched(ta.producer, 0n);
	filled.writeFrame({ payload: enc.encode("0.0"), timestamp: Timestamp.unscaled(0n) });
	front.serve(a.consume());
	const sub = front.consumer
		.track("seq")
		.subscribe(withMax({ delay: { max: Duration.millis(10_000) }, ranges: [{ start: 0n, end: 1n }] }));
	defer(() => {
		requests.close();
		sub.close();
		front.consumer.close();
		a.close();
	});
	await clock.advance(Duration.ZERO);
	const group = defined(sub.tryRecvGroup());
	expect(dec.decode((await group.readFrame())?.payload)).toBe("0.0");
	hooks.abortGroup(filled, new StreamError(StreamCode.Old));
	await expect(group.readFrame()).rejects.toMatchObject({ code: StreamCode.Old });
	expect(await isPending(requests.requestedFill())).toBe(true);
});

test("metadata completion keeps unread headers beyond a shorter replacement", async () => {
	const { a, b, active, swap, close } = await setup();
	defer(close);
	const first = copy(a).write(0n, 2, false);
	const sub = active.meta("seq").subscribe({ ranges: [{}] });
	defer(() => sub.close());
	const group = defined(await sub.recvGroup());
	defer(() => group.close());
	const finished = group.finished();
	const replacement = copy(b).write(0n, 1, false);
	defer(await swap());
	first.finish();
	expect(await isPending(finished)).toBeTrue();
	replacement.finish();
	expect(await finished).toBe(0);
	expect((await group.nextHeader())?.size).toBe(3);
	expect((await group.nextHeader())?.size).toBe(3);
	expect(await group.nextHeader()).toBeUndefined();
});

test("metadata completion leaves buffered live headers readable past the budget", async () => {
	const { a, active, close } = await setup();
	defer(close);
	const track = timedCopy(a);
	const sub = active.meta("seq").subscribe(joining(Duration.ZERO));
	defer(() => sub.close());
	track.write(0n, 2, false);
	const group = defined(await sub.recvGroup());
	defer(() => group.close());
	const finished = group.finished();
	track.write(1n);
	expect(await isPending(finished)).toBeTrue();
	expect((await group.nextHeader())?.size).toBe(3);
	expect((await group.nextHeader())?.size).toBe(3);
	await expectOld(finished);
	await expectOld(group.nextHeader());
});

test("metadata completion leaves a short close open to a later route while headers remain", async () => {
	const { a, b, active, swap, close } = await setup();
	defer(close);
	copy(a).write(0n);
	const sub = active.meta("seq").subscribe({ ranges: [{}] });
	defer(() => sub.close());
	const group = defined(await sub.recvGroup());
	defer(() => group.close());
	expect(await group.finished()).toBe(0);
	copy(b).write(0n, 2);
	defer(await swap());
	expect((await group.nextHeader())?.size).toBe(3);
	expect((await group.nextHeader())?.size).toBe(3);
	expect(await group.nextHeader()).toBeUndefined();
});

test("metadata completion can retry a refused continuation after draining headers", async () => {
	const { a, b, origin, active, swap, close } = await setup();
	defer(close);
	const first = copy(a).write(0n, 1, false);
	const sub = active.meta("seq").subscribe({ ranges: [{}] });
	defer(() => sub.close());
	const group = defined(await sub.recvGroup());
	defer(() => group.close());
	const next = copy(b);
	defer(await swap());
	first.finish();
	const finished = group.finished();
	expect(await isPending(finished)).toBeTrue();
	hooks.dropTrackGroups(next.producer, 0n, 1n, { reason: "drop" });
	expect(await finished).toBe(0);

	const c = new BroadcastProducer();
	defer(() => c.close());
	copy(c).write(0n, 2);
	defer(serve(origin, c, 0n));
	await settle();
	expect((await group.nextHeader())?.size).toBe(3);
	expect((await group.nextHeader())?.size).toBe(3);
	expect(await group.nextHeader()).toBeUndefined();
});

test.each([true, false])("an open frame follows the serving route (stream %p)", async (stream) => {
	const { a, b, active, swap, close } = await setup();
	const first = copy(a);
	const next = copy(b);
	const sub = active.track("seq").subscribe({ ranges: [{ start: 0n }] });
	await settle();
	const source = first.write(0n, 1, false);
	const reader = defined(await sub.recvGroup());
	await reader.readFrame();
	const open = source.createFrame({ size: 3, timestamp: Timestamp.unscaled(0n) });
	open.write(enc.encode("0."));
	const frame = stream ? defined(await reader.nextFrame()) : undefined;
	if (frame) expect(dec.decode(await frame.readChunk())).toBe("0.");
	const reading = frame ? frame.readChunk() : reader.readFrame().then((f) => f?.payload);
	next.write(0n, 3);
	await swap();
	expect(await isPending(reading)).toBe(false);
	expect(dec.decode(await reading)).toBe(stream ? "1" : "0.1");
	expect(dec.decode((await reader.readFrame())?.payload)).toBe("0.2");
	reader.close();
	sub.close();
	close();
});

test("lite payload forwarding continues a streamed frame across routes", async () => {
	const { a, b, active, swap, close } = await setup();
	const first = copy(a);
	const next = copy(b);
	const sub = active.track("seq").subscribe({ ranges: [{ start: 0n }] });
	await settle();
	const source = first.write(0n, 1, false);
	const group = defined(await sub.recvGroup());
	await group.readFrame();
	const timestamp = Timestamp.unscaled(0n);
	const open = source.createFrame({ size: 6, timestamp });
	open.write(enc.encode("abc"));
	const chunks = defined(await group.nextFrame());
	const transport = new TransformStream<Uint8Array, Uint8Array>();
	const writer = transport.writable.getWriter();
	const sink = new GroupProducer(0n);
	const reader = sink.consume();
	const receive = receiveFrame(new Reader(transport.readable, undefined, Version.DRAFT_07), sink, {
		size: chunks.size,
	});
	const send = sendPayload(chunks, (chunk) => writer.write(chunk), writer.closed);
	const frame = defined(await reader.nextFrame());
	expect(dec.decode(await frame.readChunk())).toBe("abc");
	const other = next.write(0n, 1, false);
	other.writeFrame(textFrame("abcdef", timestamp));
	other.finish();
	await swap();
	hooks.abortGroup(source, new StreamError(StreamCode.SessionClosed));
	await send;
	await writer.close();
	expect(await receive).toBe(true);
	expect(dec.decode(await frame.readAll())).toBe("def");
	sink.finish();
	reader.close();
	group.close();
	sub.close();
	close();
});

/** What the ordered reader hands out without waiting, as `group K`, `gap A..B`, or its error. */
function drainItems(ordered: track.Ordered): string[] {
	const items: string[] = [];
	for (;;) {
		let item: track.Item | undefined;
		try {
			item = ordered.tryNextItem();
		} catch (err) {
			items.push(`error ${err instanceof Error ? err.message : err}`);
			return items;
		}
		if (!item) return items;
		if (item.kind === "group") {
			items.push(`group ${item.group.start}`);
			item.group.close();
		} else items.push(`gap ${item.start}..${item.end}`);
	}
}

/** A route's session went away. */
const sessionClosed = () => new StreamError(StreamCode.SessionClosed);

/** A front, and routes to serve through it whose copies are received, closed with the test. */
function routes() {
	const { clock } = manual();
	const front = new Front();
	defer(() => front.consumer.close());
	return {
		clock,
		front,
		/**
		 * A route's copy, served once `serve` is called; `handled` queues the fills it is asked for. Its
		 * wire reports no range's start unless `anchored`. Mirrors the Rust `received_copy`.
		 */
		route(handled = false, anchored = false) {
			const source = new BroadcastProducer();
			const { producer, write } = copy(source);
			hooks.receiveTrack(producer);
			if (!anchored) hooks.dropAnchors(producer);
			const fills: FillGroups[] = [];
			if (handled) {
				const requests = producer.requests();
				void (async () => {
					for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill())
						fills.push(fill);
				})();
				defer(() => requests.close());
			}
			defer(() => source.close());
			let declared: Dispose | undefined;
			defer(() => declared?.());
			return {
				producer,
				write,
				fills,
				serve: (through = front) => through.serve(source.consume()),
				/** Say where the feed starts, for whatever floor the demand asks, as its session does. */
				declare(served: { start?: bigint; resolved?: boolean }) {
					const requested = hooks.requested(producer);
					const say = () => {
						const { ranges, placed } = wireHeld(requested.peek() ?? {});
						const { start } = wireSpan(placedAsTimes(ranges, placed));
						hooks.startTrack(producer, { ...served, requested: start });
						declared = requested.changed(say);
					};
					declared?.();
					say();
				},
			};
		},
		/** An ordered reader of the whole track whose groups wait up to `max`, or forever. */
		read(max?: Duration) {
			const ordered = front.consumer
				.track("seq")
				.subscribe(max ? withMax({ delay: { max }, ranges: [{}] }) : { ranges: [{}] })
				.ordered();
			defer(() => ordered.close());
			return ordered;
		},
	};
}

/** Answer each of `fills` still open with group `key` where it covers it. */
function answer(fills: FillGroups[], key: bigint): boolean {
	const fill = fills.find((fill) => fill.start <= key && key < fill.end);
	const group = fill?.accept(key);
	if (!group) return false;
	group.writeFrame({ payload: enc.encode(`${key}.0`), timestamp: Timestamp.unscaled(key) });
	group.finish();
	return true;
}

/**
 * An ordered reader of a route that dies once it delivered group 0, part of 1 if `cut`, and all of
 * 2, having read 0. Mirrors the Rust `died_above_a_lost_group`.
 */
async function diedAboveALostGroup(fx: ReturnType<typeof routes>, max: Duration | undefined, cut: boolean) {
	const a = fx.route();
	a.serve();
	const ordered = fx.read(max);
	a.write(0n);
	await settle();
	expect(drainItems(ordered)).toEqual(["group 0"]);
	if (cut) a.write(1n, 1, false);
	a.write(2n);
	hooks.abortTrack(a.producer, sessionClosed());
	return ordered;
}

// A dead session leaves a whole group above one it cut short or never sent: the lower one is the next
// route's to deliver, so the whole one waits for it, whether or not the reader looks between the
// routes. Mirrors the Rust `a_dead_route_hands_out_nothing_above_what_it_lost`.
for (const cut of [true, false]) {
	for (const looks of [true, false]) {
		test(`a dead route hands out nothing above what it lost (cut=${cut} looks=${looks})`, async () => {
			const fx = routes();
			const ordered = await diedAboveALostGroup(fx, undefined, cut);
			if (looks) expect(drainItems(ordered)).toEqual([]);
			const b = fx.route();
			for (const key of [1n, 2n, 3n]) b.write(key);
			b.serve();
			await settle();
			expect(drainItems(ordered)).toEqual(["group 1", "group 2", "group 3"]);
		});
	}
}

// No route replaces a dead one within the reader's budget: the group it lost is a gap below the one
// held back for it. Mirrors the Rust `a_dead_route_the_budget_gives_up_on_leaves_a_gap`.
for (const cut of [false, true]) {
	test(`a dead route the budget gives up on leaves a gap (cut=${cut})`, async () => {
		const fx = routes();
		const ordered = await diedAboveALostGroup(fx, Duration.millis(100), cut);
		expect(drainItems(ordered)).toEqual([]);
		const next = ordered.nextItem();
		expect(await isPending(next)).toBe(true);
		await fx.clock.advance(Duration.millis(200));
		expect(await next).toMatchObject({ kind: "gap", start: 1n, end: 2n });
		expect(drainItems(ordered)).toEqual(["group 2"]);
	});
}

// The route replacing a dead one never answers for the group it lost, and the budget runs out: that
// is a gap too. Mirrors the Rust `a_backfill_the_budget_gives_up_on_leaves_a_gap`.
for (const looked of [false, true]) {
	test(`a backfill the budget gives up on leaves a gap (looked=${looked})`, async () => {
		const fx = routes();
		const ordered = await diedAboveALostGroup(fx, Duration.millis(100), true);
		const b = fx.route(true);
		b.declare({ start: 2n, resolved: true });
		b.serve();
		await settle();
		if (looked) expect(drainItems(ordered)).toEqual([]);
		b.write(2n);
		await settle();
		expect(drainItems(ordered)).toEqual([]);
		const next = ordered.nextItem();
		expect(await isPending(next)).toBe(true);
		await fx.clock.advance(Duration.millis(400));
		expect(await next).toMatchObject({ kind: "gap", start: 1n, end: 2n });
		expect(drainItems(ordered)).toEqual(["group 2"]);
	});
}

/** The budget {@link FLAP} outlasts in two route switches. */
const GAP_BUDGET = Duration.millis(300);
const FLAP = Duration.millis(200);

/**
 * A route replacing the one that lost group 1: it repeats group 2 and leaves the fill below
 * unanswered. Mirrors the Rust `repeats_the_successor`.
 */
async function repeatsTheSuccessor(fx: ReturnType<typeof routes>) {
	const route = fx.route(true);
	route.declare({ start: 2n, resolved: true });
	route.serve();
	await settle();
	route.write(2n);
	await settle();
	return route;
}

/** Poll `ordered`, which has nothing to return, until the serving route is asked what it waits for. */
async function looks(ordered: track.Ordered) {
	for (let i = 0; i < 3; i++) {
		expect(drainItems(ordered)).toEqual([]);
		await settle();
	}
}

// Routes that each repeat only the lost group's successor share one budget for it: the reader passes
// it once the whole wait reaches the budget, however fresh the route serving then. Mirrors the Rust
// `failing_routes_share_one_budget_for_a_lost_group`.
for (const cut of [false, true]) {
	test(`failing routes share one budget for a lost group (cut=${cut})`, async () => {
		const fx = routes();
		const ordered = await diedAboveALostGroup(fx, GAP_BUDGET, cut);
		expect(drainItems(ordered)).toEqual([]);
		await fx.clock.advance(FLAP);
		const b = await repeatsTheSuccessor(fx);
		expect(drainItems(ordered)).toEqual([]);
		hooks.abortTrack(b.producer, sessionClosed());
		await repeatsTheSuccessor(fx);
		expect(drainItems(ordered)).toEqual([]);
		// No route event wakes the parked read, only the gap's deadline.
		const next = ordered.nextItem();
		await fx.clock.advance(Duration.millis(99));
		expect(await isPending(next)).toBe(true);
		await fx.clock.advance(Duration.millis(1));
		expect(await isPending(next)).toBe(false);
		expect(await next).toMatchObject({ kind: "gap", start: 1n, end: 2n });
		expect(drainItems(ordered)).toEqual(["group 2"]);
	});
}

// A route that answers for the lost group within what is left of its budget still delivers it in
// order, and a reader with a wider budget, or none, waits its own out. Mirrors the Rust
// `a_later_route_fills_a_lost_group_within_the_readers_own_budget`.
for (const [max, flaps] of [
	[GAP_BUDGET, 1],
	[Duration.millis(2000), 6],
	[undefined, 20],
] as const) {
	test(`a later route fills a lost group within the reader's own budget (max=${max?.asMillis()})`, async () => {
		const fx = routes();
		const ordered = await diedAboveALostGroup(fx, max, true);
		expect(drainItems(ordered)).toEqual([]);
		for (let i = 1; i < flaps; i++) {
			await fx.clock.advance(FLAP);
			const route = await repeatsTheSuccessor(fx);
			expect(drainItems(ordered)).toEqual([]);
			hooks.abortTrack(route.producer, sessionClosed());
		}
		await fx.clock.advance(FLAP);
		const last = await repeatsTheSuccessor(fx);
		await looks(ordered);
		expect(answer(last.fills, 1n)).toBe(true);
		await settle();
		expect(drainItems(ordered)).toEqual(["group 1", "group 2"]);
	});
}

// Moving the reader's `max` judges the wait again from where it started, not from the change.
// Mirrors the Rust `a_moved_budget_judges_a_lost_groups_wait_from_its_start`.
for (const widened of [Duration.millis(1000), undefined]) {
	test(`a moved budget judges a lost group's wait from its start (widened=${widened?.asMillis()})`, async () => {
		const fx = routes();
		const ordered = await diedAboveALostGroup(fx, GAP_BUDGET, true);
		await fx.clock.advance(FLAP);
		const b = await repeatsTheSuccessor(fx);
		expect(drainItems(ordered)).toEqual([]);
		hooks.abortTrack(b.producer, sessionClosed());
		await repeatsTheSuccessor(fx);
		ordered.update(widened ? withMax({ delay: { max: widened }, ranges: [{}] }) : { ranges: [{}] });
		await fx.clock.advance(Duration.millis(400));
		expect(drainItems(ordered)).toEqual([]);
		ordered.update(withMax({ delay: { max: GAP_BUDGET }, ranges: [{}] }));
		expect(drainItems(ordered)).toEqual(["gap 1..2", "group 2"]);
	});
}

// A hole in the feed of the route serving now is that route's own: after the gap the switch left runs
// out, the hole is still waited for on its own clock and reported. Mirrors the Rust
// `a_hole_in_the_next_routes_feed_keeps_its_own_budget`.
test("a hole in the next route's feed is still reported", async () => {
	const fx = routes();
	const ordered = await diedAboveALostGroup(fx, GAP_BUDGET, true);
	expect(drainItems(ordered)).toEqual([]);
	await fx.clock.advance(Duration.millis(100));
	const b = await repeatsTheSuccessor(fx);
	await looks(ordered);
	await fx.clock.advance(Duration.millis(50));
	b.write(4n);
	await settle();
	expect(drainItems(ordered)).toEqual([]);
	await fx.clock.advance(Duration.millis(150));
	expect(drainItems(ordered)).toEqual(["gap 1..2", "group 2"]);
	await fx.clock.advance(Duration.millis(149));
	expect(drainItems(ordered)).toEqual([]);
	await fx.clock.advance(Duration.millis(1));
	expect(drainItems(ordered)).toEqual(["gap 3..4", "group 4"]);
});

// A route's backfill brings a group between two lost ones and never the first: once the budget for
// the first runs out across routes, the one it brought still goes out ahead of the successor.
// Mirrors the Rust `a_backfilled_group_behind_an_expired_gap_is_not_passed`.
test("a backfilled group behind an expired gap is not passed", async () => {
	const fx = routes();
	const a = fx.route();
	a.serve();
	const ordered = fx.read(GAP_BUDGET);
	a.write(0n);
	await settle();
	expect(drainItems(ordered)).toEqual(["group 0"]);
	a.write(5n);
	hooks.abortTrack(a.producer, sessionClosed());
	expect(drainItems(ordered)).toEqual([]);
	await fx.clock.advance(FLAP);
	const b = fx.route(true);
	b.declare({ start: 5n, resolved: true });
	b.serve();
	await settle();
	b.write(5n);
	await settle();
	await looks(ordered);
	expect(answer(b.fills, 3n)).toBe(true);
	await settle();
	expect(drainItems(ordered)).toEqual([]);
	await fx.clock.advance(Duration.millis(100));
	expect(drainItems(ordered)).toEqual(["gap 1..3", "group 3", "gap 4..5", "group 5"]);
});

// With no route left, a group the last one lost is a gap below what it still held. Mirrors the Rust
// `the_last_routes_lost_group_is_a_gap`.
for (const cut of [false, true]) {
	for (const looks of [false, true]) {
		test(`the last route's lost group is a gap (cut=${cut} looks=${looks})`, async () => {
			const fx = routes();
			const ordered = await diedAboveALostGroup(fx, undefined, cut);
			if (looks) expect(drainItems(ordered)).toEqual([]);
			fx.front.conclude();
			await settle();
			const items = drainItems(ordered);
			expect(items.slice(0, -1)).toEqual(["gap 1..2", "group 2"]);
			expect(items.at(-1)).toStartWith("error");
		});
	}
}

// A switch splits at the newest group any route holds, even one only a fill brought, which no feed counts
// as arrived. The next route never held it, so takes it for history before its start: an ordered read
// passing it still reports a gap. Mirrors the Rust `Reader::lost_below`.
for (const died of [false, true]) {
	test(`the group a switch split at is a gap once passed (died=${died})`, async () => {
		const fx = routes();
		const a = fx.route(true);
		a.serve();
		const ordered = fx.read();
		a.write(0n);
		await settle();
		expect(drainItems(ordered)).toEqual(["group 0"]);
		void Promise.resolve(fx.front.consumer.track("seq").fetchGroup(1n)).catch(() => undefined);
		await settle();
		const filled = defined(defined(a.fills.find((fill) => fill.start <= 1n && 1n < fill.end)).accept(1n));
		const b = fx.route();
		b.declare({ start: 2n, resolved: true });
		b.serve();
		await settle();
		filled.abort();
		if (died) hooks.abortTrack(a.producer, sessionClosed());
		b.write(2n);
		await settle();
		expect(drainItems(ordered)).toEqual(["gap 1..2", "group 2"]);
	});
}

// A whole group reaches the next one, so no key between them is lost with the route that dies, nor
// waited for, whichever copy the reader still holds. Mirrors the Rust
// `a_whole_groups_span_is_no_gap_once_its_route_dies`.
for (const then of ["between", "ended", "replaced", "looked"] as const) {
	test(`a whole group's span is no gap once its route dies (${then})`, async () => {
		const fx = routes();
		const whole = (producer: track.Producer, key: bigint) => {
			const group = hooks.createEmpty(producer, key);
			group.writeFrame({ payload: enc.encode(`${key}`), timestamp: Timestamp.unscaled(key) });
			group.finishAt(key + 10n);
		};
		const a = fx.route();
		a.serve();
		const ordered = fx.read();
		whole(a.producer, 0n);
		await settle();
		expect(drainItems(ordered)).toEqual(["group 0"]);
		const replaced = then === "replaced" || then === "looked";
		if (replaced) a.write(10n, 1, false);
		else whole(a.producer, 10n);
		hooks.abortTrack(a.producer, sessionClosed());
		if (then === "between") {
			expect(drainItems(ordered)).toEqual(["group 10"]);
			return;
		}
		if (then === "ended") {
			fx.front.conclude();
			await settle();
			expect(drainItems(ordered).slice(0, -1)).toEqual(["group 10"]);
			return;
		}
		expect(drainItems(ordered)).toEqual([]);
		const b = fx.route(true);
		b.declare({ start: 10n, resolved: true });
		b.serve();
		await settle();
		if (then === "looked") {
			for (let i = 0; i < 3; i++) {
				expect(drainItems(ordered)).toEqual([]);
				await settle();
			}
		}
		whole(b.producer, 10n);
		await settle();
		expect(drainItems(ordered)).toEqual(["group 10"]);
		await settle();
		expect(b.fills.map((fill) => [fill.start, fill.end])).toEqual([]);
	});
}

// A route dies before anything was handed out, holding one whole group. A lower one may have been in
// flight unseen, which only the next route can say, so the whole one waits for it. Mirrors the Rust
// `a_first_group_waits_for_the_next_route_to_rule_out_a_lower_one`.
test("a first group waits for the next route to rule out a lower one", async () => {
	const fx = routes();
	const a = fx.route();
	a.serve();
	const ordered = fx.read();
	a.write(6n);
	await settle();
	hooks.abortTrack(a.producer, sessionClosed());
	expect(drainItems(ordered)).toEqual([]);
	const b = fx.route();
	b.serve();
	hooks.skipTrackGroups(b.producer, 0n, 5n);
	b.write(5n);
	b.write(6n);
	await settle();
	expect(drainItems(ordered)).toEqual(["group 5", "group 6"]);
});

// The last route dies before anything was handed out. The track may just start at the lowest group it
// sent, so nothing below that is a gap, while one cut short is. Mirrors the Rust
// `a_first_group_is_a_gap_only_once_it_arrived`.
for (const cut of [false, true]) {
	test(`a first group is a gap only once it arrived (cut=${cut})`, async () => {
		const fx = routes();
		const a = fx.route();
		a.serve();
		const ordered = fx.read();
		if (cut) a.write(5n, 1, false);
		a.write(6n);
		hooks.abortTrack(a.producer, sessionClosed());
		fx.front.conclude();
		await settle();
		expect(drainItems(ordered).slice(0, -1)).toEqual(cut ? ["gap 5..6", "group 6"] : ["group 6"]);
	});
}

// A route dies having cut short every group it sent, and the reader, handed nothing yet, lets its copy
// go. The next route has none of the first group, and says so as the group above lands: the first is a
// gap, however the route puts it. Mirrors the Rust `a_first_group_lost_with_its_copy_is_a_gap`.
for (const dropped of [false, true]) {
	test(`a first group lost with its copy is a gap (dropped=${dropped})`, async () => {
		const fx = routes();
		const a = fx.route();
		a.serve();
		const ordered = fx.read();
		for (const key of [5n, 6n]) a.write(key, 1, false);
		await settle();
		hooks.abortTrack(a.producer, sessionClosed());
		const b = fx.route(true);
		hooks.startsAtKeys(b.producer);
		b.declare({ start: 6n, resolved: true });
		b.serve();
		for (let i = 0; i < 3; i++) {
			await settle();
			expect(drainItems(ordered)).toEqual([]);
		}
		expect(b.fills.length).toBeGreaterThan(0);
		for (const fill of b.fills) {
			if (dropped) fill.dropGroups(5n, 6n);
			fill.close();
		}
		b.write(6n);
		await settle();
		expect(drainItems(ordered)).toEqual(["gap 5..6", "group 6"]);
	});
}

// The replacing route said at most where its feed starts, having sent no group: it has yet to say what
// became of the ones below, so the whole one waits. Mirrors the Rust
// `a_route_yet_to_send_a_group_owes_what_the_dead_one_lost`.
for (const said of ["nothing", "asked", "start"] as const) {
	test(`a route yet to send a group owes what the dead one lost (said=${said})`, async () => {
		const fx = routes();
		const ordered = await diedAboveALostGroup(fx, undefined, true);
		const b = fx.route(true);
		if (said === "asked") b.declare({});
		if (said === "start") b.declare({ start: 2n, resolved: true });
		b.serve();
		for (let i = 0; i < 3; i++) {
			await settle();
			expect(drainItems(ordered)).toEqual([]);
		}
		b.declare({ start: 2n, resolved: true });
		b.write(1n);
		b.write(2n);
		await settle();
		expect(drainItems(ordered)).toEqual(["group 1", "group 2"]);
	});
}

// The replacing route gives the lost group up, so the reader waits no more: it reports the gap and
// hands out the whole one above, whether the group had arrived cut short, whether the reader read
// between the routes, and whether the route says so itself or refuses the backfill. Mirrors the Rust
// `a_group_the_next_route_gives_up_is_a_gap_below_what_it_held_back`.
for (const cut of [false, true]) {
	for (const between of [false, true]) {
		for (const refused of [false, true]) {
			test(`a group the next route gives up is a gap below what it held back (cut=${cut} between=${between} refused=${refused})`, async () => {
				const fx = routes();
				const ordered = await diedAboveALostGroup(fx, undefined, cut);
				if (between) expect(drainItems(ordered)).toEqual([]);
				const b = fx.route(true);
				b.declare({ start: 2n, resolved: true });
				b.serve();
				await settle();
				if (refused) b.write(2n);
				else hooks.dropTrackGroups(b.producer, 1n, 2n, { reason: "drop" });
				const items: string[] = [];
				for (let i = 0; i < 4; i++) {
					await settle();
					items.push(...drainItems(ordered));
					for (const fill of b.fills.splice(0)) {
						fill.dropGroups(max(fill.start, 1n), 2n);
						fill.close();
					}
				}
				expect(items).toEqual(["gap 1..2", "group 2"]);
			});
		}
	}
}

// The replacing route says its feed starts past the lost group and then sends nothing: the reader asks
// for that group all the same, so the whole one above waits only for the answer. Mirrors the Rust
// `a_quiet_route_is_asked_for_what_the_dead_one_lost`: each wire places where the backfill starts with
// no group held, and says where its feed does, in its own way.
for (const refused of [false, true]) {
	for (const [answers, declared] of [
		[true, false],
		[false, true],
		[false, false],
	]) {
		test(`a quiet route is asked for what the dead one lost (refused=${refused} answers=${answers} declared=${declared})`, async () => {
			const fx = routes();
			const ordered = await diedAboveALostGroup(fx, undefined, true);
			const b = fx.route(true, true);
			if (answers) hooks.timeStarts(b.producer, [[1n, 1n]]);
			else hooks.startsAtKeys(b.producer);
			b.declare(declared ? { start: 3n } : { start: 3n, resolved: true });
			b.serve();
			// Its session answers what the parked read asks, which alone looks again.
			const next = ordered.nextItem();
			await settle();
			const fill = defined(b.fills.find((fill) => fill.start <= 1n && 1n < fill.end));
			if (refused) fill.dropGroups(1n, 2n);
			else expect(answer([fill], 1n)).toBe(true);
			fill.close();
			const item = defined(await next);
			if (refused) expect(item).toMatchObject({ kind: "gap", start: 1n, end: 2n });
			else expect(item).toMatchObject({ kind: "group", group: { start: 1n } });
			await settle();
			expect(drainItems(ordered)).toEqual(["group 2"]);
		});
	}
}

// The replacing route gives a lost group up while there is nothing to hand out yet, and the reader
// polls: the gap still goes out before the next group does. Mirrors the Rust
// `a_gap_given_up_before_the_next_group_outlives_its_copy`.
for (const cut of [false, true]) {
	for (const refused of [false, true]) {
		for (const above of [false, true]) {
			test(`a gap given up before the next group outlives its copy (cut=${cut} refused=${refused} above=${above})`, async () => {
				const fx = routes();
				const a = fx.route();
				a.serve();
				const ordered = fx.read();
				a.write(0n);
				await settle();
				expect(drainItems(ordered)).toEqual(["group 0"]);
				if (cut) a.write(1n, 1, false);
				if (above) a.write(2n, 1, false);
				hooks.abortTrack(a.producer, sessionClosed());
				const b = fx.route(true);
				b.declare({ start: 2n, resolved: true });
				b.serve();
				await settle();
				if (!refused) hooks.dropTrackGroups(b.producer, 1n, 2n, { reason: "drop" });
				const items: string[] = [];
				const turn = async () => {
					await settle();
					items.push(...drainItems(ordered));
					for (const fill of b.fills.splice(0)) {
						if (fill.end > 1n) fill.dropGroups(max(fill.start, 1n), min(fill.end, 2n));
						fill.close();
					}
				};
				for (let i = 0; i < 3; i++) await turn();
				b.write(2n);
				for (let i = 0; i < 3; i++) await turn();
				expect(items).toEqual(["gap 1..2", "group 2"]);
			});
		}
	}
}

// A standby answers what it was asked with fills, while it still owes one about a key below them: they
// wait for it, however often the reader looks. Mirrors the Rust
// `a_filled_group_waits_for_the_answer_below_it`.
test("a filled group waits for the answer below it", async () => {
	const fx = routes();
	const a = fx.route();
	a.serve();
	const ordered = fx.read();
	a.write(0n);
	await settle();
	expect(drainItems(ordered)).toEqual(["group 0"]);
	a.write(5n, 1, false);
	hooks.skipTrackGroups(a.producer, 1n, 2n);
	hooks.skipTrackGroups(a.producer, 3n, 4n);
	hooks.abortTrack(a.producer, sessionClosed());
	const b = fx.route(true);
	b.declare({ start: 5n, resolved: true });
	b.serve();
	await settle();
	b.write(5n);
	for (let i = 0; i < 2; i++) {
		await settle();
		expect(drainItems(ordered)).toEqual([]);
	}
	await settle();
	expect(answer(b.fills, 4n)).toBe(true);
	for (let i = 0; i < 3; i++) {
		await settle();
		expect(drainItems(ordered)).toEqual([]);
	}
	expect(answer(b.fills, 2n)).toBe(true);
	await settle();
	expect(drainItems(ordered)).toEqual(["group 2", "group 4", "group 5"]);
});

// A group lands above the one a fill still owes, and the cache lets it go before the reader gets there:
// once the fill answers, it is handed out or reported as a gap, whether or not the reader looked while
// it was held. Mirrors the Rust `a_group_evicted_above_a_waiting_reader_is_accounted_for`.
for (const looked of [false, true]) {
	for (const whole of [false, true]) {
		test(`a group evicted above a waiting reader is accounted for (looked=${looked} whole=${whole})`, async () => {
			const fx = routes();
			const a = fx.route();
			a.serve();
			const ordered = fx.read();
			a.write(0n);
			await settle();
			expect(drainItems(ordered)).toEqual(["group 0"]);
			a.write(1n, 1, false);
			a.write(2n, 1, false);
			hooks.abortTrack(a.producer, sessionClosed());
			const b = fx.route(true);
			b.declare({ start: 2n, resolved: true });
			b.serve();
			await settle();
			const lost = b.write(2n, 1, whole);
			b.write(3n);
			await settle();
			const items: string[] = [];
			if (looked) items.push(...drainItems(ordered));
			hooks.abortGroup(lost, new StreamError(StreamCode.Evicted));
			b.write(1n);
			for (let i = 0; i < 4; i++) {
				await settle();
				items.push(...drainItems(ordered));
				for (const fill of b.fills.splice(0)) {
					fill.dropGroups(fill.start, fill.end);
					fill.close();
				}
			}
			expect(["group 2", "gap 2..3"]).toContain(items[1]);
			expect([items[0], items[2]]).toEqual(["group 1", "group 3"]);
		});
	}
}

// A front holds a group back behind one its route's fill still owes: a front reading that one as a
// copy waits for both, though a route replacing it offers one above. Mirrors the Rust
// `a_front_owes_a_group_it_holds_behind_a_fill`.
test("a front owes a group it holds behind a fill", async () => {
	const fx = routes();
	const outer = new Front();
	defer(() => outer.consumer.close());
	const a = fx.route();
	a.serve();
	outer.serve(fx.front.consumer);
	const ordered = outer.consumer
		.track("seq")
		.subscribe({ ranges: [{}] })
		.ordered();
	defer(() => ordered.close());
	a.write(0n);
	await settle();
	expect(drainItems(ordered)).toEqual(["group 0"]);
	const [, lost] = [1n, 2n, 3n].map((key) => a.write(key, 1, key !== 2n));
	hooks.abortGroup(defined(lost), new StreamError(StreamCode.Evicted));
	const b = fx.route(true);
	b.declare({ start: 3n, resolved: true });
	b.write(3n);
	b.serve();
	for (const expected of [["group 1"], []]) {
		await settle();
		expect(drainItems(ordered)).toEqual(expected);
	}
	const c = fx.route();
	c.declare({ start: 4n, resolved: true });
	c.serve(outer);
	c.write(4n);
	for (let i = 0; i < 3; i++) {
		await settle();
		expect(drainItems(ordered)).toEqual([]);
	}
	const fill = defined(b.fills.find((fill) => fill.start <= 2n && 2n < fill.end));
	fill.dropGroups(2n, 3n);
	const items: string[] = [];
	for (let i = 0; i < 4; i++) {
		await settle();
		items.push(...drainItems(ordered));
	}
	expect(items).toEqual(["gap 2..3", "group 3", "group 4"]);
});

// An ordered reader waiting below a missing group holds no more than its cache does, however many
// groups land above it, whether it reads the track or a front. Mirrors the Rust
// `a_reader_waiting_at_a_gap_stays_bounded`.
for (const resumed of [false, true]) {
	test(`a reader waiting at a gap stays bounded (resumed=${resumed})`, async () => {
		const WARM = 256n;
		const fx = routes();
		const { producer, serve } = fx.route(true);
		hooks.poolTrack(producer, new Pool({ expiry: Duration.millis(100) }));
		serve();
		// Up to the missing group, so the reader asks for nothing the cache lets go above it.
		const upTo: track.Subscription = { ranges: [{ end: 1n }] };
		const ordered = (resumed ? fx.front.consumer.track("seq") : producer).subscribe(upTo).ordered();
		defer(() => ordered.close());
		const payload = new Uint8Array(64);
		const feed = async (from: bigint, to: bigint) => {
			const items: string[] = [];
			for (let key = from; key < to; key++) {
				const group = hooks.createEmpty(producer, key);
				group.writeFrame({ payload, timestamp: Timestamp.unscaled(key) });
				group.finish();
				await fx.clock.advance(Duration.millis(10));
				items.push(...drainItems(ordered));
			}
			Bun.gc(true);
			return { items, objects: heapStats().objectCount };
		};
		expect((await feed(0n, 1n)).items).toEqual(["group 0"]);
		// Far past the cache's expiry before measuring, so everything it bounds is at its size.
		const warm = await feed(2n, WARM);
		const later = await feed(WARM, 5n * WARM);
		expect([...warm.items, ...later.items]).toEqual([]);
		// Under one object for each group that landed since, so none is kept.
		expect(later.objects - warm.objects).toBeLessThan(Number(4n * WARM));
	});
}

// A route that aborted once its wire settled leaves a late reader nothing to wait for, bounded or not:
// it ends as a plain read of the copy does. One reaching below still meets the group the route lost.
// Mirrors the Rust `a_bounded_read_past_what_a_settled_route_lost_ends`.
for (const start of [0n, 1n]) {
	for (const end of [undefined, 2n, 5n]) {
		test(`a read from ${start} to ${end} of a settled route that lost group 0`, async () => {
			const fx = routes();
			const a = fx.route(false, true);
			hooks.proveTrack(a.producer);
			a.declare({ start: 0n, resolved: true });
			a.serve();
			a.write(0n, 1, false).abort();
			a.write(1n);
			a.write(2n);
			const range = end === undefined ? { start } : { start, end };
			const sub = fx.front.consumer.track("seq").subscribe({ ranges: [range] });
			defer(() => sub.close());
			await settle();
			const got: bigint[] = [];
			for (let group = sub.tryRecvGroup(); group; group = sub.tryRecvGroup()) got.push(group.start);
			expect(got.sort()).toEqual([1n, 2n]);
			hooks.endTrack(a.producer, { group: 3n, frame: 0 });
			hooks.settleTail(a.producer);
			hooks.abortTrack(a.producer, new Error("boom"));
			const read = sub.recvGroup().then(
				(group) => (group ? "group" : "clean"),
				() => "error",
			);
			await settle();
			const ended = await Promise.race([read, yieldNow().then(() => "open")]);
			if (start === 1n) expect(ended).toBe("clean");
			else expect(["error", "open"]).toContain(ended);
		});
	}
}
