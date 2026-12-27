// How each reader's disposition record settles drops, skips, and evictions through a relay: a
// publisher's session feeds a relay's received copy, which serves a viewer's session from it,
// all on mock transports and a manual clock. Mirrors rs/moq-net/tests/integration/drop_record.rs.

import { afterEach, expect, mock, spyOn, test } from "bun:test";
import { Duration, Elapsed, timeout } from "@moq/clock";
import type { Manual } from "@moq/clock/test";
import * as cache from "../cache.ts";
import { useManualClock } from "../clock.test-util.ts";
import { accept, connect } from "../connection/index.ts";
import { defined } from "../defined.test-util.ts";
import { StreamCode, toStreamCode } from "../error.ts";
import { holeError, hooks, type Recv, staleHole } from "../internal.ts";
import { createMockTransportPair } from "../mock.ts";
import { Producer as OriginProducer } from "../origin.ts";
import * as Path from "../path.ts";
import type { Reader } from "../stream.ts";
import { withMax } from "../subscription.test-util.ts";
import { Timescale, Timestamp } from "../time.ts";
import type { Subscription, Subscriber as TrackSubscriber } from "../track.ts";
import { wireOf } from "../wire.ts";
import { SubscribeDrop, SubscribeOld, SubscribeSkip, SubscribeStart, SubscribeUpdate } from "./subscribe.ts";
import { ALPN_06, ALPN_07, Version } from "./version.ts";

const manual = useManualClock();

const url = new URL("https://localhost:4443/test");
const path = Path.from("room");

afterEach(() => mock.restore());

// A hop of the chain: the publisher to the relay, or the relay to the viewer.
type Hop = "up" | "down";

// A SUBSCRIBE_DROP, SUBSCRIBE_SKIP, or SUBSCRIBE_OLD a subscriber decoded, and on which hop.
interface Heard {
	reader: Reader;
	hop: Hop;
	// Heard on a subscription opened after the chain's two, such as a recovery: its drops refuse
	// only the fills owing the groups then, and settle no copy's record.
	recovery: boolean;
	kind: "drop" | "skip" | "old";
	start: bigint;
	end: bigint;
	/** For `old`, the max age it was judged under. */
	maxAge?: number;
}

/**
 * Listen to every subscribe response the chain decodes. A hop is named by the order its first
 * SUBSCRIBE_START arrives: the relay's upstream START always comes first, since its downstream
 * START waits on it. A drop matching `hold` is kept from its subscriber until released, as one
 * still in flight.
 */
function tap() {
	const hops = new Map<Reader, { hop: Hop; recovery: boolean }>();
	const heard: Heard[] = [];
	const updates: SubscribeUpdate[] = [];
	const held: (() => void)[] = [];
	let hold: ((heard: Heard) => boolean) | undefined;

	const start = SubscribeStart.decode.bind(SubscribeStart);
	spyOn(SubscribeStart, "decode").mockImplementation(async (r, version) => {
		if (!hops.has(r)) hops.set(r, { hop: hops.size === 0 ? "up" : "down", recovery: hops.size >= 2 });
		return start(r, version);
	});
	const hear = async (r: Reader, entry: Omit<Heard, "reader" | "hop" | "recovery">) => {
		const full: Heard = { reader: r, ...(hops.get(r) ?? { hop: "down", recovery: true }), ...entry };
		heard.push(full);
		if (full.kind !== "skip" && hold?.(full)) await new Promise<void>((release) => held.push(release));
	};
	const drop = SubscribeDrop.decode.bind(SubscribeDrop);
	spyOn(SubscribeDrop, "decode").mockImplementation(async (r, version) => {
		const msg = await drop(r, version);
		await hear(r, { kind: "drop", start: msg.start, end: msg.end });
		return msg;
	});
	const skip = SubscribeSkip.decode.bind(SubscribeSkip);
	spyOn(SubscribeSkip, "decode").mockImplementation(async (r, version) => {
		const msg = await skip(r, version);
		await hear(r, { kind: "skip", start: msg.start, end: msg.end });
		return msg;
	});
	const old = SubscribeOld.decode.bind(SubscribeOld);
	spyOn(SubscribeOld, "decode").mockImplementation(async (r, version) => {
		const msg = await old(r, version);
		await hear(r, { kind: "old", start: msg.start, end: msg.end, maxAge: msg.maxAge });
		return msg;
	});
	const update = SubscribeUpdate.decodeMaybe.bind(SubscribeUpdate);
	spyOn(SubscribeUpdate, "decodeMaybe").mockImplementation(async (r, version) => {
		const msg = await update(r, version);
		if (msg) updates.push(msg);
		return msg;
	});

	return {
		heard,
		updates,
		held,
		/** The drops, skips, and stale verdicts heard on `hop` from entry `from` on, as `[kind, start, end, maxAge]`. */
		on(hop: Hop, from = 0) {
			return heard
				.slice(from)
				.filter((entry) => entry.hop === hop)
				.map((entry) => [entry.kind, entry.start, entry.end, entry.maxAge]);
		},
		/** {@link on}, but only the chain's own subscriptions, no recovery's. */
		main(hop: Hop): unknown[][] {
			return heard
				.filter((entry) => entry.hop === hop && !entry.recovery)
				.map((entry) => [entry.kind, entry.start, entry.end, entry.maxAge]);
		},
		hold(fn: ((heard: Heard) => boolean) | undefined) {
			hold = fn;
		},
		/** Hand every held drop to its subscriber. */
		release() {
			for (const release of held.splice(0)) release();
		},
	};
}

/**
 * A publisher's session on `up` to a relay, and the relay's session on `down` to a viewer. The
 * relay serves the viewer from its received copy of the publisher's broadcast, as a JS relay does.
 * The publisher's track caches into a pool that never ages a group out, so it still holds what the
 * relay and the viewer evict on the manual clock. Its groups are keyed in `timescale` units.
 */
async function chain(up: Version, down: Version, timescale = Timescale.MILLI) {
	const alpn = (version: Version) => (version === Version.DRAFT_07 ? ALPN_07 : ALPN_06);
	const upstream = createMockTransportPair(alpn(up));
	const downstream = createMockTransportPair(alpn(down));
	const source = new OriginProducer();
	const relay = new OriginProducer();
	const [publisher, ingest, serve, viewer] = await Promise.all([
		connect({ url, transport: upstream.client, publish: source.consume() }),
		accept({ transport: upstream.server, url }),
		accept({ transport: downstream.server, url, publish: relay.consume() }),
		connect({ url, transport: downstream.client }),
	]);
	const sessions = [publisher, ingest, serve, viewer];
	let ended = false;
	for (const session of sessions) {
		void session.closed.then(() => {
			ended = true;
		});
	}

	const claim = relay.claim(path);
	const serving = (async () => {
		for await (const request of claim.requested()) request.serve(wireOf(ingest).consume(request.path));
	})();
	const broadcast = source.route(path).broadcast;
	const track = defined(broadcast.createTrack("video", { timescale, maxAge: null }));
	hooks.poolTrack(track, new cache.Pool({}));
	const remote = wireOf(viewer).consume(path);

	return {
		track,
		remote,
		/**
		 * Write a group presenting at `millis`, its key, with `size` bytes of payload, below the newest
		 * group or not, skipping nothing: the track's keys are milliseconds, so an append would skip
		 * every one between groups.
		 */
		write(millis: number, size = 1) {
			const group = hooks.createEmpty(track, BigInt(Math.floor(Timestamp.fromMillis(millis).as(timescale))));
			group.writeFrame({ payload: new Uint8Array(size), timestamp: Timestamp.fromMillis(millis) });
			group.finish();
		},
		/** How many FETCHes the relay sent upstream, and the viewer sent the relay. */
		fetches() {
			return { up: upstream.server.sendStreams.bidi.length, down: downstream.client.sendStreams.bidi.length };
		},
		/** Whether any session closed. */
		ended: () => ended,
		/** Wait until the publisher's track has a subscriber through the relay. */
		async reached() {
			const demand = track.demand();
			while (!demand.wanted.peek()) await demand.wanted.changed();
		},
		async close() {
			remote.close();
			broadcast.close();
			claim.close();
			await serving;
			for (const session of sessions) session.abort();
			source.close();
			relay.close();
		},
	};
}

/**
 * The next thing `reader` settles: a group, a drop or skip, its end, or its error. Once `signal`
 * aborts it stops reading and never resolves, so a read given up takes nothing from the reader.
 */
async function next(reader: TrackSubscriber, signal?: AbortSignal): Promise<Recv> {
	for (;;) {
		if (signal?.aborted) return new Promise<Recv>(() => {});
		const recv = hooks.tryRecvGroup(reader, true);
		if (recv.kind !== "idle" && recv.kind !== "boundary") return recv;
		await new Promise<void>((resolve) => {
			const wake = () => {
				dispose();
				signal?.removeEventListener("abort", wake);
				resolve();
			};
			const dispose = hooks.groupChanged(reader, wake);
			signal?.addEventListener("abort", wake);
		});
	}
}

/** The next thing `reader` settles, or undefined once `ms` of manual time passed without it. */
async function within(clock: Manual, reader: TrackSubscriber, ms = 1000): Promise<Recv | undefined> {
	const controller = new AbortController();
	try {
		return await clock.drive(timeout(Duration.millis(ms), next(reader, controller.signal)));
	} catch (err) {
		if (err instanceof Elapsed) return undefined;
		throw err;
	} finally {
		// A read still pending would otherwise take the next group from whoever reads after.
		controller.abort();
	}
}

/** Drain pending work, then step manual time 10 ms at a time, until `ready` holds. */
async function until(clock: Manual, ready: () => boolean): Promise<void> {
	await clock.advance(Duration.ZERO);
	for (let i = 0; i < 1000 && !ready(); i++) await clock.advance(Duration.millis(10));
	expect(ready()).toBe(true);
}

/** What a read settled, in a comparable shape. */
function settled(recv: Recv | undefined): unknown[] {
	if (!recv) return ["nothing"];
	switch (recv.kind) {
		case "group":
			return ["group", recv.group.start];
		case "drop":
			return [recv.reason === "skip" ? "skip" : "drop", recv.start, recv.end, toStreamCode(holeError(recv))];
		case "error":
			return ["error", recv.error];
		default:
			return [recv.kind];
	}
}

/** Everything `reader` settles until it goes quiet for a second of manual time, or ends. */
async function drain(clock: Manual, reader: TrackSubscriber): Promise<unknown[][]> {
	const got: unknown[][] = [];
	for (;;) {
		const recv = await within(clock, reader);
		if (!recv) return got;
		got.push(settled(recv));
		if (recv.kind === "done" || recv.kind === "error") return got;
	}
}

/** The sequences of the groups among `rows`, in order. */
function groupsOf(rows: unknown[][]): unknown[] {
	return rows
		.filter((row) => row[0] === "group")
		.map((row) => row[1] as bigint)
		.sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));
}

const WIDE: Subscription = withMax({ delay: { max: null }, order: "ascending", ranges: [{ start: 0n }] });

// Groups 1 to 4 after group 0 at 0s: 1 and 2 end 3s and 4s behind the 6s edge, and 3 starts 3s
// behind it, so a 1.5s budget gives up 1 and 2 and still takes 3.
function behindTheEdge(write: (millis: number) => void) {
	for (const millis of [1000, 2000, 3000, 6000]) write(millis);
}

// Readers on the viewer while the publisher still holds groups 0 to 5 and the relay and the
// viewer evicted all but group 5: `owed` subscribed before the eviction and read nothing, `fresh`
// subscribes after it, and `widened` was told the groups its max expired were old and widens to history
// after it. Each is filled through the relay and never told a group was dropped. Mirrors the Rust
// `a_relay_eviction_is_filled_by_range_for_every_reader`.
async function relayEvicted(readers: ("owed" | "fresh" | "widened")[]): Promise<void> {
	using clock = manual();
	const wire = tap();
	const chained = await chain(Version.DRAFT_07, Version.DRAFT_07);
	// The first reader takes every group, so the relay's copy received them all.
	const first = chained.remote.track("video").subscribe(WIDE);
	const owed = chained.remote.track("video").subscribe(WIDE);
	await chained.reached();
	for (let key = 0n; key < 5n; key++) chained.write(Number(key) * 1000);
	const read: unknown[][] = [];
	for (let i = 0; i < 5; i++) read.push(settled(await next(first)));
	expect(groupsOf(read)).toEqual([0n, 1000n, 2000n, 3000n, 4000n]);
	// Half a second expires groups 0 to 2 behind the 4s edge, so the live join, starting at the oldest
	// group, names each of them old.
	const widened = chained.remote.track("video").subscribe(withMax({ delay: { max: Duration.millis(500) } }));
	const stale = await drain(clock, widened);
	expect(stale.filter((row) => row[0] !== "group")).toEqual([
		["drop", 0n, 1n, StreamCode.Old],
		["drop", 1000n, 1001n, StreamCode.Old],
		["drop", 2000n, 2001n, StreamCode.Old],
	]);
	expect(groupsOf(stale)).toEqual([3000n, 4000n]);

	// The relay and the viewer age out everything but the live edge; the publisher keeps it all.
	await clock.advance(cache.DEFAULT_EXPIRY.add(Duration.millis(10_000)));
	chained.write(5000);
	expect(settled(await next(first))).toEqual(["group", 5000n]);
	const before = chained.fetches();

	const all = [0n, 1000n, 2000n, 3000n, 4000n, 5000n];
	for (const name of readers) {
		let reader: TrackSubscriber;
		let expected = all;
		if (name === "owed") reader = owed;
		else if (name === "fresh") reader = chained.remote.track("video").subscribe(WIDE);
		else {
			// History from group 0 replaces the join, so it takes every group it hasn't read.
			reader = widened;
			reader.update(WIDE);
			expected = [0n, 1000n, 2000n, 5000n];
		}
		const rows = await drain(clock, reader);
		expect(rows.filter((row) => row[0] !== "group")).toEqual([]);
		expect(groupsOf(rows)).toEqual(expected);
		reader.close();
	}
	// Filled through the relay from the publisher, and never named dropped on either hop.
	const after = chained.fetches();
	expect(after.up).toBeGreaterThan(before.up);
	expect(after.down).toBeGreaterThan(before.down);
	expect(wire.heard).toEqual([]);
	expect(chained.ended()).toBe(false);

	for (const reader of [first, owed, widened]) reader.close();
	await chained.close();
}

// Mirrors Rust `a_relay_eviction_is_filled_by_range_for_every_reader` in
// rs/moq-net/tests/integration/drop_record.rs.
test("a group the relay evicted while the publisher holds it is filled for a new and an owed reader", () =>
	relayEvicted(["fresh", "owed"]));

// Mirrors Rust `a_relay_eviction_is_filled_by_range_for_every_reader` in
// rs/moq-net/tests/integration/drop_record.rs.
test("a group the relay evicted while the publisher holds it is filled for a widened reader", () =>
	relayEvicted(["widened"]));

test("publisher skip boundary reaches late direct and relayed readers", async () => {
	using clock = manual();
	const chained = await chain(Version.DRAFT_07, Version.DRAFT_07);
	const pool = new cache.Pool({ expiry: Duration.millis(1000) });
	hooks.poolTrack(chained.track, pool);
	for (const key of [0, 3]) {
		chained.track.appendGroup({ timestamp: Timestamp.fromMillis(key), payload: new Uint8Array(1) }).finish();
	}
	await clock.advance(Duration.secs(3));
	pool.sweep();
	const history = withMax({ ranges: [{ start: 0n, end: 3n }], delay: { max: null }, order: "ascending" });
	for (const reader of [chained.track.subscribe(history), chained.remote.track("video").subscribe(history)]) {
		const ordered = reader.ordered();
		const gap = await clock.drive(ordered.nextItem());
		expect(gap).toMatchObject({ kind: "gap", start: 0n, end: 1n });
		if (gap?.kind === "gap") expect(toStreamCode(gap.error)).toBe(StreamCode.NotFound);
		expect((await clock.drive(ordered.nextGroup()))?.start).toBe(3n);
		expect(ordered.tryNextSkip()).toEqual({ start: 1n, end: 3n });
		reader.close();
	}
	await chained.close();
});

// Mirrors Rust `an_origin_eviction_drop_is_forwarded_final` in
// rs/moq-net/tests/integration/drop_record.rs.
test("an origin's dropped groups reach a relay reader not found, and no update re-offers them", async () => {
	using clock = manual();
	const wire = tap();
	const chained = await chain(Version.DRAFT_07, Version.DRAFT_07);
	const reader = chained.remote.track("video").subscribe(withMax({ delay: { max: Duration.millis(2000) } }));
	await chained.reached();
	chained.write(0);
	expect(settled(await next(reader))).toEqual(["group", 0n]);
	// The groups before 200 and between 200 and 400 the origin no longer has.
	hooks.dropTrackGroups(chained.track, 1n, 200n, { reason: "drop" });
	chained.write(200);
	hooks.dropTrackGroups(chained.track, 201n, 400n, { reason: "drop" });
	chained.write(400);
	// Recovery subscriptions are independent. Hold each one's first low-range drop until another
	// recovery has decoded the later range, then read that later drop before releasing the held
	// responses to force the legal reversed arrival on the reader.
	const recoveries = new Set<Reader>();
	const heldRecoveries = new Set<Reader>();
	wire.hold((heard) => {
		if (heard.hop !== "down" || !heard.recovery || heard.kind !== "drop") return false;
		recoveries.add(heard.reader);
		if (heard.start !== 1n || heldRecoveries.has(heard.reader)) return false;
		heldRecoveries.add(heard.reader);
		return true;
	});
	await until(
		clock,
		() =>
			recoveries.size > 0 &&
			wire.held.length > 0 &&
			wire.heard.some(
				(heard) =>
					heard.hop === "down" &&
					heard.recovery &&
					recoveries.has(heard.reader) &&
					heard.kind === "drop" &&
					heard.start === 201n &&
					!heldRecoveries.has(heard.reader),
			),
	);
	const beforeRelease: unknown[][] = [];
	for (;;) {
		const row = settled(await next(reader));
		beforeRelease.push(row);
		if (row[0] !== "group") break;
	}
	expect(beforeRelease.at(-1)).toEqual(["drop", 201n, 400n, StreamCode.NotFound]);
	wire.hold(undefined);
	wire.release();
	const got = [...beforeRelease, ...(await drain(clock, reader))];
	expect(groupsOf(got)).toEqual([200n, 400n]);
	// A not-found drop is its subscription's alone, so the relay records none: its reader asks a
	// recovery for the groups, which the origin names not found.
	const notFound = [
		["drop", 1n, 200n, StreamCode.NotFound],
		["drop", 201n, 400n, StreamCode.NotFound],
	];
	const drops = got.filter((row) => row[0] !== "group");
	expect(drops).toHaveLength(notFound.length);
	expect(drops).toEqual(expect.arrayContaining(notFound));
	const wired = notFound.map(([kind, start, end]) => [kind, start, end, undefined]);
	expect(wire.main("up")).toEqual(wired);
	const downstream = wire.main("down");
	expect(downstream).toHaveLength(wired.length);
	expect(downstream).toEqual(expect.arrayContaining(wired));

	// A widening and a narrowing each reach the publisher, and neither drops nor offers them again.
	const heard = wire.heard.length;
	reader.update(withMax({ delay: { max: Duration.millis(60_000) } }));
	await until(clock, () => wire.updates.length >= 2);
	reader.update(withMax({ delay: { max: Duration.millis(1000) } }));
	await until(clock, () => wire.updates.length >= 4);
	chained.track.finish();
	expect(await drain(clock, reader)).toEqual([["done"]]);
	expect(wire.heard.slice(heard)).toEqual([]);
	expect(chained.ended()).toBe(false);

	reader.close();
	await chained.close();
});
for (const down of [Version.DRAFT_06, Version.DRAFT_07]) {
	const name = down === Version.DRAFT_07 ? "lite-07" : "lite-06";
	test(`through a lite-06 hop, a widened ${name} reader recovers stale groups, and a shrink sends no drops`, async () => {
		using clock = manual();
		const wire = tap();
		// Keyed by the second, so the groups behindTheEdge writes leave no keys between them to
		// read as dropped over lite-06, which can't say they were never produced.
		const chained = await chain(Version.DRAFT_06, down, Timescale.SECOND);
		const reader = chained.remote.track("video").subscribe(withMax({ delay: { max: Duration.millis(1500) } }));
		await chained.reached();
		chained.write(0);
		expect(settled(await next(reader))).toEqual(["group", 0n]);
		behindTheEdge(chained.write);
		// The original budget settles on both untyped drops as OLD.
		const got: unknown[][] = [];
		for (let i = 0; i < 4; i++) got.push(settled(await next(reader)));
		expect(got.filter((row) => row[0] === "drop")).toEqual([
			["drop", 1n, 2n, StreamCode.Old],
			["drop", 2n, 3n, StreamCode.Old],
		]);
		expect(wire.on("up")).toEqual([
			["drop", 1n, 2n, undefined],
			["drop", 2n, 3n, undefined],
		]);

		// Widening recovers both groups. A subsequent reader finds them in the cache.
		reader.update(withMax({ delay: { max: Duration.millis(60_000) } }));
		const recovered = await drain(clock, reader);
		expect(groupsOf(recovered)).toEqual([1n, 2n]);
		const rest = recovered.filter(([kind]) => kind !== "group");

		const fresh = chained.remote
			.track("video")
			.subscribe(withMax({ delay: { max: Duration.millis(60_000) }, order: "ascending", ranges: [{}] }));
		expect(groupsOf(await drain(clock, fresh))).toEqual([0n, 1n, 2n, 3n, 6n]);

		// Asking from the oldest group also exposes the missing keys between 3 and 6.
		rest.push(...(await drain(clock, reader)));

		// A shrink sends no drops upstream, and downstream only names again what the first budget gave
		// up, or the missing keys nothing had named, which it puts past the budget.
		fresh.close();
		const heard = wire.heard.length;
		const updates = wire.updates.length;
		reader.update(withMax({ delay: { max: Duration.millis(500) } }));
		await until(clock, () => wire.updates.length >= updates + 2);
		rest.push(...(await drain(clock, reader)));
		expect(wire.on("up", heard)).toEqual([]);
		for (const row of wire.on("down", heard)) expect(["1..3", "4..6"]).toContain(`${row[1]}..${row[2]}`);
		chained.track.finish();
		expect([...rest, ...(await drain(clock, reader))]).toEqual([["drop", 4n, 6n, StreamCode.Old], ["done"]]);
		expect(chained.ended()).toBe(false);

		reader.close();
		await chained.close();
	});
}

// Mirrors the Rust `a_reported_drop_is_fetched_for_a_widened_reader`, through a lite-06 upstream: the
// relay's copy brings the group back once a viewer asks for it with a wider budget.
test("through a lite-06 upstream, a group reported dropped as it lands reaches a widened lite-07 viewer", async () => {
	using clock = manual();
	const chained = await chain(Version.DRAFT_06, Version.DRAFT_07);
	for (let key = 0n; key < 10n; key++) {
		if (key !== 7n) chained.write(Number(key) * 1000);
	}
	// Reaches groups 5 and up, which the publisher resolved from the budget.
	const first = chained.remote
		.track("video")
		.subscribe(withMax({ delay: { max: Duration.millis(3500) }, ranges: [{}] }));
	await chained.reached();
	expect(groupsOf(await drain(clock, first))).toEqual([5000n, 6000n, 8000n, 9000n]);

	// Group 7 lands once its successor is older than 3.5s by the clock, so the lite-06
	// publisher reports it dropped, final for the relay's subscription but judged under its
	// budget: the publisher still holds the group.
	await clock.advance(Duration.millis(4500));
	chained.write(7000);
	expect(groupsOf(await drain(clock, first))).toEqual([]);

	// Widening alone takes back group 7 and every group below the start that the budget expired, before
	// another reader joins.
	first.update(withMax({ delay: { max: Duration.millis(60_000) }, ranges: [{}] }));
	expect(groupsOf(await drain(clock, first))).toEqual([0n, 1000n, 2000n, 3000n, 4000n, 7000n]);
	const second = chained.remote
		.track("video")
		.subscribe(withMax({ delay: { max: Duration.millis(60_000) }, ranges: [{}] }));
	expect(groupsOf(await drain(clock, second))).toEqual([
		0n,
		1000n,
		2000n,
		3000n,
		4000n,
		5000n,
		6000n,
		7000n,
		8000n,
		9000n,
	]);
	expect(groupsOf(await drain(clock, first))).toEqual([]);

	chained.track.finish();
	for (const reader of [first, second]) expect(groupsOf(await drain(clock, reader))).toEqual([]);
	expect(chained.ended()).toBe(false);

	first.close();
	second.close();
	await chained.close();
});

// The maintainer exempted lite-06 upstream / lite-07 downstream widenings from cache
// transparency on 2026-12-06 (https://github.com/moq-dev/moq/issues/10929). That case
// relied on a false final DROP below the new start. The relay still owes its cached groups.
test("a lite-06 upstream leaves history open when a wider lite-07 reader joins", async () => {
	using clock = manual();
	const wire = tap();
	const chained = await chain(Version.DRAFT_06, Version.DRAFT_07);
	// One group per second, so a max picks how far behind the 9s edge a join reaches.
	for (let key = 0n; key < 10n; key++) chained.write(Number(key) * 1000);
	const narrow = chained.remote
		.track("video")
		.subscribe(withMax({ delay: { max: Duration.millis(2500) }, ranges: [{}] }));
	await chained.reached();
	expect(groupsOf(await drain(clock, narrow))).toEqual([6000n, 7000n, 8000n, 9000n]);

	const wide = chained.remote
		.track("video")
		.subscribe(withMax({ delay: { max: Duration.millis(6500) }, ranges: [{}] }));
	const reached = [2000n, 3000n, 4000n, 5000n, 6000n, 7000n, 8000n, 9000n];
	expect(groupsOf(await drain(clock, wide))).toEqual(reached);
	expect(wire.main("up")).toEqual([]);
	// A lite-06 copy carries no timescale and ages a group by when it arrived, so the narrow reader is
	// offered the groups re-sent just now too.
	expect(groupsOf(await drain(clock, narrow))).toEqual([2000n, 3000n, 4000n, 5000n]);

	chained.track.finish();
	narrow.close();
	wide.close();
	await chained.close();
});

// Groups 1 and 2 are judged stale for the relay's subscription, under a 1.5s budget, a run the
// relay's copy shares with all its readers, then the relay forgot that run: it aged out past the
// pool's idle window. The readers in `readers` subscribe next:
// a narrow one is judged stale for groups 1 and 2 while the viewer still holds the run, and takes
// them once every hop forgot it, and a wide one is filled them through the relay from
// the publisher, which still holds them.
async function lostRun(readers: ("wide" | "narrow")[]): Promise<void> {
	using clock = manual();
	const wire = tap();
	const chained = await chain(Version.DRAFT_07, Version.DRAFT_07);
	const reader = chained.remote.track("video").subscribe(withMax({ delay: { max: Duration.millis(1500) } }));
	await chained.reached();
	chained.write(0);
	expect(settled(await next(reader))).toEqual(["group", 0n]);
	behindTheEdge(chained.write);
	const got: unknown[][] = [];
	for (let i = 0; i < 4; i++) got.push(settled(await next(reader)));
	expect(got.filter((row) => row[0] === "drop")).toEqual([
		["drop", 1000n, 1001n, StreamCode.Old],
		["drop", 2000n, 2001n, StreamCode.Old],
	]);

	// Past the pool's idle window the relay's copy and the viewer's forget the run.
	await clock.advance(cache.DEFAULT_EXPIRY.mul(2));
	chained.write(6100, 64 * 1024);
	// It ages out the keys between the groups too, which no hop ever named, so the reader hears of them.
	const aged: unknown[][] = [];
	while (aged.length < 4) aged.push(settled(await next(reader)));
	expect(aged.filter((row) => row[0] !== "drop")).toEqual([["group", 6100n]]);
	expect(aged.filter((row) => row[0] === "drop")).toEqual([
		["drop", 1n, 1000n, StreamCode.Old],
		["drop", 1001n, 2000n, StreamCode.Old],
		["drop", 2001n, 3000n, StreamCode.Old],
	]);
	const before = chained.fetches();
	const heard = wire.heard.length;

	for (const name of readers) {
		if (name === "wide") {
			const wide = chained.remote.track("video").subscribe(WIDE);
			const filled = await drain(clock, wide);
			// The keys between the groups, given up as old for the narrower budget, are asked again:
			// the publisher never had them.
			const missing = filled.filter((row) => row[0] !== "group");
			expect(missing).toHaveLength(3);
			expect(missing).toEqual(
				expect.arrayContaining([
					["drop", 1n, 1000n, StreamCode.NotFound],
					["drop", 1001n, 2000n, StreamCode.NotFound],
					["drop", 2001n, 3000n, StreamCode.NotFound],
				]),
			);
			expect(groupsOf(filled)).toEqual(expect.arrayContaining([1000n, 2000n]));
			expect(chained.fetches().up).toBeGreaterThan(before.up);
			wide.close();
		} else {
			// Judged stale by its own budget while the viewer still holds the run. Once every hop forgot
			// it, the relay recovers it with no max delay, as the Rust `Recovery` does, so the narrow
			// reader takes the stale history: no hop still holds a newer group to judge it by.
			const narrow = chained.remote.track("video").subscribe(
				withMax({
					delay: { max: Duration.millis(1500) },
					ranges: [{ start: 1000n }],
				}),
			);
			expect(groupsOf(await drain(clock, narrow))).toEqual([1000n, 2000n, 3000n, 6000n, 6100n]);
			narrow.close();
		}
	}
	// Nothing a narrow budget gave up is named on the wire but as OLD, which settles no wider reader.
	// A recovery stops a group no fill owes any more, which its publisher names back in a drop when
	// the stop beats the stream's end: that drop settles nothing.
	if (readers.includes("wide")) {
		const final = wire.heard
			.slice(heard)
			.filter((row) => row.kind === "skip" || (row.kind === "drop" && !row.recovery));
		expect(final).toEqual([]);
	}
	expect(chained.ended()).toBe(false);

	reader.close();
	await chained.close();
}

test("a sequence whose run the relay forgot is judged by a narrow reader", () => lostRun(["narrow"]));

test("a sequence whose run the relay forgot is filled for a wide reader", () => lostRun(["narrow", "wide"]));

const BILLIONS = 1n << 40n;

// Mirrors Rust `a_huge_run_settles_in_one_step` in
// rs/moq-net/tests/integration/drop_record.rs.
test("a run of billions of sequences is settled by each reader in one step, dropped or skipped", async () => {
	using clock = manual();
	const wire = tap();
	const chained = await chain(Version.DRAFT_07, Version.DRAFT_07);
	const narrow = chained.remote.track("video").subscribe(withMax({ delay: { max: Duration.millis(1500) } }));
	const wide = chained.remote.track("video").subscribe(withMax({ delay: { max: null }, order: "ascending" }));
	await chained.reached();
	chained.write(0);
	for (const reader of [narrow, wide]) expect(settled(await next(reader))).toEqual(["group", 0n]);
	const before = chained.fetches();

	hooks.dropTrackGroups(chained.track, 1n, 1n + BILLIONS, { reason: "drop" });
	hooks.skipTrackGroups(chained.track, 1n + BILLIONS, 1n + 2n * BILLIONS);
	chained.write(Number(1n + 2n * BILLIONS));
	// The skip is final for the relay, and the drop is its subscription's alone, so each reader asks
	// for the dropped run again, in one recovery the publisher names not found.
	for (const reader of [narrow, wide]) {
		const got = await drain(clock, reader);
		expect(got).toHaveLength(3);
		expect(got).toEqual(
			expect.arrayContaining([
				["drop", 1n, 1n + BILLIONS, StreamCode.NotFound],
				["skip", 1n + BILLIONS, 1n + 2n * BILLIONS, StreamCode.Skip],
				["group", 1n + 2n * BILLIONS],
			]),
		);
	}
	// Each run goes out as it was learned, as one message.
	expect(wire.main("up")).toEqual([
		["drop", 1n, 1n + BILLIONS, undefined],
		["skip", 1n + BILLIONS, 1n + 2n * BILLIONS, undefined],
	]);
	expect(wire.main("down")).toEqual(
		expect.arrayContaining([
			["drop", 1n, 1n + BILLIONS, undefined],
			["skip", 1n + BILLIONS, 1n + 2n * BILLIONS, undefined],
		]),
	);
	// One recovery each for the readers and the relay's own reader, however many sequences the run holds.
	expect(chained.fetches().up - before.up).toBeLessThanOrEqual(3);

	for (const reader of [narrow, wide]) reader.close();
	await chained.close();
});

// Mirrors Rust `a_huge_run_settles_in_one_step` in
// rs/moq-net/tests/integration/drop_record.rs.
for (const judged of ["unsettled by a widening", "forgotten by the relay"] as const) {
	test(`a run of billions ${judged} is judged again in one step`, async () => {
		using clock = manual();
		const chained = await chain(Version.DRAFT_07, Version.DRAFT_07);
		const reader = chained.remote.track("video").subscribe(withMax({ delay: { max: Duration.millis(1500) } }));
		// An unbounded reader keeps the relay's subscription unbounded too.
		const wide =
			judged === "forgotten by the relay"
				? chained.remote.track("video").subscribe(withMax({ delay: { max: null } }))
				: undefined;
		await chained.reached();
		chained.write(0);
		expect(settled(await next(reader))).toEqual(["group", 0n]);
		if (judged === "unsettled by a widening")
			hooks.dropTrackGroups(chained.track, 1n, 1n + BILLIONS, staleHole(1500));
		else hooks.skipTrackGroups(chained.track, 1n, 1n + BILLIONS);
		chained.write(Number(1n + BILLIONS));
		const expected = judged === "unsettled by a widening" ? StreamCode.Old : StreamCode.Skip;
		expect(settled(await next(reader))[3]).toBe(expected);
		expect(settled(await next(reader))).toEqual(["group", 1n + BILLIONS]);
		if (wide) await drain(clock, wide);
		const before = chained.fetches();

		if (judged === "unsettled by a widening") reader.update(withMax({ delay: { max: null } }));
		else await clock.advance(cache.DEFAULT_EXPIRY.mul(2));
		const after = await drain(clock, reader);
		expect(after.length).toBeLessThanOrEqual(1);
		// The relay's recovery and its reader's each ask once: a not-found answer is the asking
		// subscription's alone, so neither settles the other.
		expect(chained.fetches().up - before.up).toBeLessThanOrEqual(2);

		reader.close();
		wide?.close();
		await chained.close();
	});
}

// A relay warmed by a narrow reader serves a widened newcomer what a cold one would, and a later one
// too, over a lite-06 upstream. Mirrors the Rust `a_warm_relay_serves_a_wider_newcomer_what_a_cold_one_would`.
test("through a lite-06 upstream, a warm relay serves every widened newcomer what a cold one would", async () => {
	using clock = manual();
	const chained = await chain(Version.DRAFT_06, Version.DRAFT_07);
	for (let key = 0n; key < 10n; key++) chained.write(Number(key) * 1000);
	const narrow = chained.remote
		.track("video")
		.subscribe(withMax({ delay: { max: Duration.millis(3500) }, ranges: [{}] }));
	await chained.reached();
	expect(groupsOf(await drain(clock, narrow))).toEqual([5000n, 6000n, 7000n, 8000n, 9000n]);
	const all = [0n, 1000n, 2000n, 3000n, 4000n, 5000n, 6000n, 7000n, 8000n, 9000n];
	const newcomers = [0, 1].map(() =>
		chained.remote.track("video").subscribe(withMax({ delay: { max: Duration.millis(60_000) }, ranges: [{}] })),
	);
	for (const reader of newcomers) expect(groupsOf(await drain(clock, reader))).toEqual(all);
	for (const reader of [narrow, ...newcomers]) reader.close();
	await chained.close();
});

// A lite-06 upstream starts at the oldest group its max age leaves and names none below it, so a relay
// reports its viewers a lower start. A viewer reading in order still waits on nothing below the first
// group it wants, whether the publisher left those out as stale or never held them. Mirrors the Rust
// `an_ordered_viewer_behind_a_lite_06_upstream_waits_on_nothing_below_its_first_group`.
test.each([
	[0, 3500, 5],
	[0, 7500, 1],
	[4, 3500, 5],
	[4, 7500, 4],
])(
	"through a lite-06 upstream, an ordered viewer of a track held from group %i waits on nothing below its first group within %i ms",
	async (held, budget, first) => {
		using clock = manual();
		// One group per tick, so no key between two of them is owed.
		const chained = await chain(Version.DRAFT_06, Version.DRAFT_07, Timescale.SECOND);
		for (let key = held; key < 10; key++) chained.write(key * 1000);
		const viewer = chained.remote
			.track("video")
			.subscribe(withMax({ delay: { max: Duration.millis(budget) }, order: "ascending" }))
			.ordered();
		const joined = clock.now();
		for (let key = first; key < 10; key++) {
			const group = viewer.nextGroup();
			await clock.drive(group);
			expect((await group)?.start).toBe(BigInt(key));
		}
		// Nothing waited out a grace for a group nobody sends.
		expect(clock.now().since(joined).lt(Duration.millis(500))).toBe(true);
		viewer.close();
		await chained.close();
	},
);
