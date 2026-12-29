// How a JS relay's received copy answers a viewer's lite-07 fetch: by what its upstream
// subscription feeds it, as the Rust copy judges a fetch's holes. A publisher's session feeds the
// relay's copy, which serves each viewer's session from it, all on mock transports with a 50 ms
// link and a manual clock. Mirrors rs/moq-net/tests/integration/fetch_fanout.rs.

import { expect, test } from "bun:test";
import { Duration, sleep, timeout } from "@moq/clock";
import type { Manual } from "@moq/clock/test";
import type { Consumer as BroadcastConsumer } from "../broadcast.ts";
import { useManualClock } from "../clock.test-util.ts";
import { accept, connect } from "../connection/index.ts";
import { defined } from "../defined.test-util.ts";
import { StreamCode } from "../error.ts";
import { WireRoute } from "../hop.ts";
import * as Identity from "../identity.ts";
import { ALPN as IETF_ALPN } from "../ietf/version.ts";
import { createMockTransportPair } from "../mock.ts";
import { Producer as OriginProducer } from "../origin.ts";
import * as Path from "../path.ts";
import { withMax } from "../subscription.test-util.ts";
import { Timescale, Timestamp } from "../time.ts";
import type { Producer, Subscriber, Subscription } from "../track.ts";
import { wireOf } from "../wire.ts";
import { DataType, StreamId } from "./stream.ts";
import { ALPN_06, ALPN_07 } from "./version.ts";

const manual = useManualClock();

const url = new URL("https://localhost:4443/test");
const path = Path.from("room");
const enc = new TextEncoder();
const dec = new TextDecoder();
const LATENCY = Duration.millis(50);
const STALL = Duration.millis(5_000);
const SECOND = Duration.millis(1_000);

/** Ranges `ranges` of every group, oldest first. */
function keys(...ranges: { start: bigint; end?: bigint }[]): Subscription {
	return withMax({ delay: { max: null }, order: "ascending", ranges });
}

/**
 * A publisher's lite-07 session to a relay holding `count` groups, and `viewers` lite-07 sessions
 * from the relay, each serving its viewer the relay's received copy of the publisher's broadcast,
 * or by `via`, the logical front a route of that broadcast lands in. Mirrors the Rust `fanned`.
 */
async function fanned(
	count: number,
	viewers: number,
	via: "session" | "front" = "session",
	up: string = ALPN_07,
	maxAge: Duration | null = null,
) {
	const upstream = createMockTransportPair(up, up === ALPN_07 ? { latency: LATENCY } : {});
	const source = new OriginProducer();
	const relay = new OriginProducer();
	const [publisher, ingest] = await Promise.all([
		connect({ url, transport: upstream.client, publish: source.consume() }),
		accept({ transport: upstream.server, url }),
	]);
	const sessions = [publisher, ingest];
	const remotes: BroadcastConsumer[] = [];
	for (let i = 0; i < viewers; i++) {
		const downstream = createMockTransportPair(ALPN_07, { latency: LATENCY });
		const [serve, viewer] = await Promise.all([
			accept({ transport: downstream.server, url, publish: relay.consume() }),
			connect({ url, transport: downstream.client }),
		]);
		sessions.push(serve, viewer);
		remotes.push(wireOf(viewer).consume(path));
	}
	// One copy of the publisher's broadcast, which every viewer reads through the relay.
	const copy = wireOf(ingest).consume(path);
	// A carried identity, so the route's request resolves to a front.
	const table = new OriginProducer();
	const identity = Identity.parse("01900000-0000-7000-8000-000000000001");
	const received = wireOf(table).receive(path, WireRoute.normalize({ identity, cost: 1n }));
	const routing = (async () => {
		for await (const request of received.requested()) request.serve(copy.clone());
	})();
	const routed = table.consume().request(path);
	const claim = relay.claim(path);
	const serving = (async () => {
		for await (const request of claim.requested()) {
			const front = via === "front" ? routed.active.peek() : copy;
			if (front) request.serve(front.clone());
			else request.reject(new Error("no route"));
		}
	})();
	const broadcast = source.route(path).broadcast;
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge }));
	for (let key = 0; key < count; key++) write(track, key);
	// What the relay writes on each bidi stream it opens upstream, and the publisher on each uni.
	const asked = upstream.server.recordBidiWrites();
	const sent = upstream.client.recordUniWrites();
	return {
		track,
		copy,
		viewers: remotes,
		/** The size of each SUBSCRIBE the relay sent upstream, its updates included. */
		subscribes: () =>
			asked.filter((written) => written.first === StreamId.Subscribe).map((written) => written.bytes),
		/** How many groups the publisher sent the relay. */
		groups: () => sent.filter((written) => written.first === DataType.Group).length,
		/** The size of each group stream the publisher sent the relay. */
		sizes: () => sent.filter((written) => written.first === DataType.Group).map((written) => written.bytes),
		async close() {
			for (const remote of remotes) remote.close();
			broadcast.close();
			claim.close();
			routed.close();
			received.close();
			await Promise.all([serving, routing]);
			copy.close();
			for (const session of sessions) session.abort();
			for (const origin of [source, relay, table]) origin.close();
		},
	};
}

// A stream that reset before it finished leaves the next read owed its own answer.
test.each(["fetch", "bounded read"])("fetch fanout: a warm relay answers a %s after an abort", async (next) => {
	using clock = manual();
	const chain = await fanned(0, 2, "front");
	try {
		const open = chain.track.appendGroup({ payload: enc.encode("payload"), timestamp: Timestamp.fromMillis(0) });
		const group = await clock.drive(chain.viewers[0].track("video").fetchGroup(0n));
		expect(await clock.drive(group.readFrame())).toBeDefined();
		open.abort();
		expect(await clock.drive(group.readFrame()).catch((error) => error)).toBeInstanceOf(Error);
		group.close();
		const track = chain.viewers[1].track("video");
		if (next === "fetch") {
			const result = await clock.drive(track.fetchGroup(0n)).catch((error) => error);
			expect(result).toMatchObject({ code: StreamCode.NotFound });
		} else {
			const history = track.subscribe({ ranges: [{ end: 0n }] });
			expect(await clock.drive(history.recvGroup())).toBeUndefined();
			history.close();
		}
	} finally {
		await chain.close();
	}
});

// A bounded read resumes the copy while a live join is being placed. The publisher can
// still start the join at the whole group the relay holds, even with no track max age.
test("fetch fanout: a live join beside a bounded read keeps its fresh first group", async () => {
	using clock = manual();
	const chain = await fanned(1, 3, "front");
	try {
		await fetchWhole(clock, chain.viewers[0], 0n);
		write(chain.track, 82);
		const bounded = chain.viewers[1].track("video").subscribe(keys({ start: 0n, end: 0n }));
		const live = chain.viewers[2].track("video").subscribe({
			ranges: [{ start: { live: { min: Duration.ZERO, max: Duration.millis(200) } } }],
		});
		expect(await readGroups(clock, bounded, 1)).toEqual([0n]);
		expect(await readGroups(clock, live, 2)).toEqual([0n, 82n]);
		bounded.close();
		live.close();
	} finally {
		await chain.close();
	}
});

// Both missing groups were stale for the live reader. Its narrower budget cannot answer
// the bounded reader's own fetch of the two keys on either side of the skip.
test("fetch fanout: history ends after two refusals beside a narrow live join", async () => {
	using clock = manual();
	const chain = await fanned(0, 2, "front", ALPN_07, Duration.secs(5));
	try {
		const append = (key: number) =>
			chain.track
				.appendGroup({ payload: enc.encode("payload"), timestamp: Timestamp.fromMillis(key) })
				.finishAt(BigInt(key + 1));
		for (const key of [0, 2000, 4000]) append(key);
		const live = chain.viewers[0]
			.track("video")
			.subscribe({ ranges: [{ start: { live: { min: Duration.ZERO, max: SECOND } } }] });
		expect(await readGroups(clock, live, 1)).toEqual([4000n]);
		append(8000);
		expect(await readGroups(clock, live, 1)).toEqual([8000n]);
		const history = chain.viewers[1].track("video").subscribe({ ranges: [{ end: 2000n }] });
		expect(await clock.drive(history.recvGroup())).toBeUndefined();
		history.close();
		live.close();
	} finally {
		await chain.close();
	}
});

// A live group whose stream reset before the publisher skipped it must be recovered through a
// fresh subscription. Once learned, the permanent skip is reusable by later fetches.
test.each([2000, 0])("fetch fanout: a warm relay fetches the skip of open group %i", async (key) => {
	using clock = manual();
	const chain = await fanned(0, 3, "session", ALPN_07, Duration.ZERO);
	try {
		const append = (at: number) =>
			chain.track.appendGroup({ payload: enc.encode("payload"), timestamp: Timestamp.fromMillis(at) });
		const early = key === 0 ? append(key) : undefined;
		const live = chain.viewers[0].track("video").subscribe();
		await clock.drive(live.info());
		const open = early ?? append(key);
		const group = defined(await clock.drive(live.recvGroup()));
		expect(group.start).toBe(BigInt(key));
		expect(await clock.drive(group.readFrame())).toBeDefined();
		append(4000).finishAt(4001n);
		expect(await readGroups(clock, live, 1)).toEqual([4000n]);
		const reset = await clock.drive(group.readFrame()).catch((error) => error);
		expect(reset).toBeInstanceOf(Error);
		open.skip();
		for (const viewer of chain.viewers.slice(1)) {
			const fetch = viewer.track("video").fetchGroup(BigInt(key));
			const result = await clock.drive(fetch).catch((error) => error);
			expect(result).toMatchObject({ code: StreamCode.Skip });
			expect(chain.subscribes()).toHaveLength(2);
		}
		group.close();
		live.close();
	} finally {
		await chain.close();
	}
});

// The same reset with no skip behind it: a bounded read asks upstream once and ends with that answer,
// rather than wait on the verdict the live copy was lost with. Mirrors the Rust
// `a_warm_relay_answers_a_bounded_read_of_an_unskipped_open_group`.
test.each([2000, 0])("fetch fanout: a warm relay answers a bounded read of unskipped open group %i", async (key) => {
	using clock = manual();
	const chain = await fanned(0, 3, "session", ALPN_07, Duration.ZERO);
	try {
		const append = (at: number) =>
			chain.track.appendGroup({ payload: enc.encode("payload"), timestamp: Timestamp.fromMillis(at) });
		const early = key === 0 ? append(key) : undefined;
		const live = chain.viewers[0].track("video").subscribe();
		await clock.drive(live.info());
		if (!early) append(key);
		const group = defined(await clock.drive(live.recvGroup()));
		expect(group.start).toBe(BigInt(key));
		expect(await clock.drive(group.readFrame())).toBeDefined();
		append(4000).finishAt(4001n);
		expect(await readGroups(clock, live, 1)).toEqual([4000n]);
		expect(await clock.drive(group.readFrame()).catch((error) => error)).toBeInstanceOf(Error);
		for (const [index, viewer] of chain.viewers.slice(1).entries()) {
			const at = BigInt(key);
			const reader = viewer
				.track("video")
				.subscribe(keys({ start: at, end: at }))
				.ordered();
			const item = await clock.drive(timeout(STALL, reader.nextItem()));
			expect(item).toMatchObject({ kind: "gap", start: at, end: at + 1n, error: { code: StreamCode.NotFound } });
			// The live subscription, then one recovery a read: its drop speaks for no other.
			expect(chain.subscribes()).toHaveLength(index + 2);
			reader.close();
		}
		group.close();
		live.close();
	} finally {
		await chain.close();
	}
});

// A relay adds a fetch of an expired group to the subscription it already holds upstream. The
// publisher names the group given up as it answers the range, though another is still being sent and
// the track is over. Mirrors the Rust `a_fetch_of_an_expired_group_added_to_a_subscription_is_answered`.
test.each([false, true])("fetch fanout: a fetch of an expired group is answered, finished %p", async (finished) => {
	using clock = manual();
	const chain = await fanned(1, 2, "session", ALPN_07, Duration.ZERO);
	try {
		chain.track.appendGroup({ payload: enc.encode("payload"), timestamp: Timestamp.fromMillis(2000) });
		if (finished) chain.track.finish();
		const held = await clock.drive(timeout(STALL, chain.viewers[0].track("video").fetchGroup(2000n)));
		await clock.advance(SECOND);
		const fetch = chain.viewers[1].track("video").fetchGroup(0n);
		const result = await clock.drive(timeout(STALL, fetch)).catch((error) => error);
		expect(result).toMatchObject({ code: StreamCode.NotFound });
		held.close();
	} finally {
		await chain.close();
	}
});

/** Write group `key` of `track` with one frame presenting at `key` ms, its key. */
function write(track: Producer, key: number): void {
	track.appendGroup({ payload: enc.encode("payload"), timestamp: Timestamp.fromMillis(key) }).finish();
}

/** Fetch group `key` through `remote` and read it whole, failing on a stall. */
async function fetchWhole(clock: Manual, remote: BroadcastConsumer, key: bigint): Promise<void> {
	const group = await clock.drive(timeout(STALL, remote.track("video").fetchGroup(key)));
	expect(group.start).toBe(key);
	const frame = await clock.drive(timeout(STALL, group.readFrame()));
	expect(dec.decode(frame?.payload)).toBe("payload");
	expect(await clock.drive(timeout(STALL, group.readFrame()))).toBeUndefined();
}

// A completed lite-06 fetch can be repeated after its first reader closes. The relay retires the
// old feed but must keep serving the completed group from its copy.
test.each([ALPN_06, ALPN_07])("fetch fanout: repeated complete fetch through a %s relay", async (up) => {
	using clock = manual();
	const chain = await fanned(2, 1, "session", up);
	try {
		await fetchWhole(clock, chain.viewers[0], 0n);
		await clock.advance(SECOND);
		await fetchWhole(clock, chain.viewers[0], 0n);
		await fetchWhole(clock, chain.viewers[0], 1n);
	} finally {
		await chain.close();
	}
});

/** Read `count` groups from `reader`, failing on a stall, returning their keys in order. */
async function readGroups(clock: Manual, reader: Subscriber, count: number): Promise<bigint[]> {
	const got: bigint[] = [];
	while (got.length < count) {
		const group = defined(await clock.drive(timeout(STALL, reader.recvGroup())));
		got.push(group.start);
		group.close();
	}
	return got.sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));
}

// A relay whose upstream subscription covers only some groups fills a viewer's fetch of a group it
// leaves out, which that subscription never delivers.
test.each(["session", "front"] as const)(
	"fetch fanout: a fetch outside the relay's subscription is filled, via %s",
	async (via) => {
		using clock = manual();
		const chain = await fanned(3, 2, via);
		try {
			// Group 0 alone, by time, so the relay subscribes upstream for it and learns of group 2.
			const reader = chain.viewers[0].track("video").subscribe(keys({ start: 0n, end: 0n }));
			expect(await readGroups(clock, reader, 1)).toEqual([0n]);
			await fetchWhole(clock, chain.viewers[1], 1n);
			reader.close();
		} finally {
			await chain.close();
		}
	},
);

// A relay copy no reader subscribes to any more, still held by a fetch of its own, answers a
// viewer's fetch of a group it holds, asking nothing upstream.
test("fetch fanout: an idle relay copy answers a fetch", async () => {
	using clock = manual();
	const chain = await fanned(4, 3);
	// Asked of nothing that answers, so the relay's fetch of a later group holds its copy.
	const requests = chain.track.requests();
	try {
		const reader = chain.viewers[0].track("video").subscribe(keys({ start: 0n }));
		expect(await readGroups(clock, reader, 4)).toEqual([0n, 1n, 2n, 3n]);
		// A relay's own lite-07 fetch goes to the wire beside its copy, so a viewer's holds it.
		const holding = chain.viewers[2].track("video").fetchGroup(9n);
		holding.catch(() => {});
		await clock.advance(SECOND);
		reader.close();
		await clock.advance(SECOND);
		const sent = chain.groups();
		await fetchWhole(clock, chain.viewers[1], 3n);
		await clock.advance(SECOND);
		expect(chain.groups()).toBe(sent);
	} finally {
		requests.close();
		await chain.close();
	}
});

// A relay fetch of history its copy holds counts in no demand, so it never widens the copy's
// upstream subscription, which feeds only later groups, whether the relay serves its copy or a
// front a route of it lands in.
test.each(["session", "front"] as const)(
	"fetch fanout: a fetch of history the relay holds asks nothing upstream, via %s",
	async (via) => {
		using clock = manual();
		const chain = await fanned(4, 2, via);
		try {
			const reader = chain.viewers[0].track("video").subscribe(keys({ start: 0n }));
			expect(await readGroups(clock, reader, 4)).toEqual([0n, 1n, 2n, 3n]);
			reader.update(keys({ start: 3n }));
			await clock.advance(SECOND);
			const asked = chain.subscribes();
			expect(asked).toHaveLength(1);
			const sent = chain.groups();
			await fetchWhole(clock, chain.viewers[1], 1n);
			await clock.advance(SECOND);
			expect(chain.subscribes()).toEqual(asked);
			expect(chain.groups()).toBe(sent);
			reader.close();
		} finally {
			await chain.close();
		}
	},
);

// A cold relay asks its upstream once for each newest group a viewer fetches as it is written: the
// subscription the read asks for delivers it, never a fill beside it, though the relay's copy sits
// idle with nothing reached when the first fetch arrives.
test("fetch fanout: a cold relay asks upstream once for the newest group", async () => {
	using clock = manual();
	const chain = await fanned(0, 1);
	try {
		// Accepted ahead of the first group, so the relay's copy is idle and unfed.
		await clock.drive(timeout(STALL, chain.copy.track("video").info()));
		for (let key = 0; key < 3; key++) {
			write(chain.track, key);
			await fetchWhole(clock, chain.viewers[0], BigInt(key));
		}
		await clock.advance(SECOND);
		// Each fetch asks with a bounded SUBSCRIBE, and a fill would open another.
		expect(chain.subscribes()).toHaveLength(3);
	} finally {
		await chain.close();
	}
});

// A relay copy whose only upstream range waits on a group past the live edge still answers a fetch
// of an older group it does not hold: that range never delivers it, so the fetch is filled rather
// than held until the later group is produced.
test("fetch fanout: a history fetch beside a waiting past-edge fetch is filled", async () => {
	using clock = manual();
	const chain = await fanned(20, 3);
	try {
		// The relay learns the live edge, group 19, by fetching it.
		await fetchWhole(clock, chain.viewers[0], 19n);
		await clock.advance(SECOND);
		let waited = false;
		const waiting = chain.viewers[1]
			.track("video")
			.fetchGroup(25n)
			.then((group) => {
				waited = true;
				return group;
			});
		waiting.catch(() => {});
		await clock.advance(SECOND);
		await fetchWhole(clock, chain.viewers[2], 5n);
		expect(waited).toBe(false);
		for (let key = 20; key <= 25; key++) write(chain.track, key);
		const group = await clock.drive(timeout(STALL, waiting));
		expect(group.start).toBe(25n);
	} finally {
		await chain.close();
	}
});

// A cold relay asks its upstream once for an older group a viewer fetches: the request the read
// makes while the relay's copy is still requested delivers it, never a fill beside it once the copy
// learns the group is history, however long its publisher takes to fill it.
test("fetch fanout: a cold relay asks upstream once for an older group", async () => {
	using clock = manual();
	const chain = await fanned(0, 1);
	// Created through the handler, which still produces the groups below them.
	const requests = chain.track.requests();
	for (let key = 4; key < 10; key++)
		requests.createGroup({ payload: enc.encode("payload"), timestamp: Timestamp.fromMillis(key) }).finish();
	let fills = 0;
	void (async () => {
		for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill()) {
			fills++;
			await sleep(Duration.millis(500));
			const group = fill.accept(3n);
			if (group) {
				group.writeFrame({ payload: enc.encode("payload"), timestamp: Timestamp.fromMillis(3) });
				group.finish();
			}
			fill.close();
		}
	})();
	try {
		await fetchWhole(clock, chain.viewers[0], 3n);
		await clock.advance(SECOND);
		expect(chain.subscribes()).toHaveLength(1);
		expect(fills).toBe(1);
	} finally {
		requests.close();
		await chain.close();
	}
});

// A relay fetch waiting on a group its upstream subscription still covers asks for it once that
// subscription stops covering it, rather than wait on a feed that no longer brings it.
test("fetch fanout: a waiting fetch is asked once the feed drops its group", async () => {
	using clock = manual();
	const chain = await fanned(0, 2);
	// Held, so group 1 may still be created below group 2.
	const requests = chain.track.requests();
	const create = (key: number) =>
		requests.createGroup({ payload: enc.encode("payload"), timestamp: Timestamp.fromMillis(key) }).finish();
	create(0);
	create(2);
	try {
		const reader = chain.viewers[0].track("video").subscribe(keys({ start: 0n, end: 1n }, { start: 2n }));
		expect(await readGroups(clock, reader, 2)).toEqual([0n, 2n]);
		// Group 1 is not written yet, so the relay's fetch of it waits on the feed covering it.
		const fetching = chain.viewers[1].track("video").fetchGroup(1n);
		fetching.catch(() => {});
		await clock.advance(SECOND);
		reader.update(keys({ start: 0n, end: 0n }, { start: 2n }));
		await clock.advance(SECOND);
		create(1);
		const group = await clock.drive(timeout(STALL, fetching));
		expect(group.start).toBe(1n);
		reader.close();
	} finally {
		requests.close();
		await chain.close();
	}
});

// A relay's history fetch that counts in no demand still holds the copy it reads: the live viewer
// whose subscription feeds that copy leaving mid-fill neither releases the copy nor drops the fill,
// and a fetch arriving after it left is still filled.
test.each(["session", "front"] as const)(
	"fetch fanout: a history fetch outlives the live viewer leaving mid-fill, via %s",
	async (via) => {
		using clock = manual();
		const chain = await fanned(0, 3, via);
		// Created through the handler, which still produces the groups below them.
		const requests = chain.track.requests();
		for (let key = 4; key < 10; key++)
			requests.createGroup({ payload: enc.encode("payload"), timestamp: Timestamp.fromMillis(key) }).finish();
		void (async () => {
			for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill()) {
				await sleep(Duration.millis(500));
				for (let key = fill.wanted(); key !== undefined; key = fill.wanted()) {
					if (key !== 2n && key !== 3n) {
						fill.dropGroups(key, key + 1n);
						continue;
					}
					const group = defined(fill.accept(key));
					group.writeFrame({ payload: enc.encode("payload"), timestamp: Timestamp.fromMillis(Number(key)) });
					group.finish();
				}
				fill.close();
			}
		})();
		try {
			// A live join, so the relay's copy holds group 9 alone and reached the history below it.
			const reader = chain.viewers[0].track("video").subscribe(withMax({ delay: { max: Duration.millis(1) } }));
			expect(await readGroups(clock, reader, 1)).toEqual([9n]);
			await clock.advance(SECOND);
			const fetching = chain.viewers[1].track("video").fetchGroup(3n);
			fetching.catch(() => {});
			await clock.advance(Duration.millis(200));
			reader.close();
			await clock.advance(Duration.millis(100));
			// Only the fetch of group 3 holds the copy now, and its fill is still out.
			await fetchWhole(clock, chain.viewers[2], 2n);
			const group = await clock.drive(timeout(STALL, fetching));
			expect(group.start).toBe(3n);
			const frame = await clock.drive(timeout(STALL, group.readFrame()));
			expect(dec.decode(frame?.payload)).toBe("payload");
		} finally {
			requests.close();
			await chain.close();
		}
	},
);

// A relay copy a moq-transport session feeds by FETCH alone, for a bounded reader below its live
// edge, stays up for a lite-07 viewer's history fetch apart from the demand after that reader
// leaves mid-fill, whether or not the reader widened to a live SUBSCRIBE and narrowed back first.
test.each([false, true])(
	"fetch fanout: a moq-transport history copy outlives its last counted reader mid-fill, widened %p",
	async (widened) => {
		// Connected before the manual clock, under which this moq-transport handshake never settles.
		const chain = await fanned(0, 2, "session", IETF_ALPN.DRAFT_22);
		using clock = manual();
		// Created through the handler, which still produces the groups below them.
		const requests = chain.track.requests();
		for (let key = 4; key < 10; key++)
			requests.createGroup({ payload: enc.encode("payload"), timestamp: Timestamp.fromMillis(key) }).finish();
		void (async () => {
			for (let fill = await requests.requestedFill(); fill; fill = await requests.requestedFill()) {
				const wanted = fill.wanted();
				if (wanted === 3n) await sleep(Duration.millis(500));
				for (let key = wanted; key !== undefined; key = fill.wanted()) {
					if (key !== 3n) {
						fill.dropGroups(key, key + 1n);
						continue;
					}
					const group = defined(fill.accept(key));
					group.writeFrame({ payload: enc.encode("payload"), timestamp: Timestamp.fromMillis(3) });
					group.finish();
				}
				fill.close();
			}
		})();
		try {
			// Bounded below the live edge, so the relay reads the track's status and FETCHes, and never
			// subscribes upstream.
			const reader = chain.viewers[0].track("video").subscribe(keys({ start: 4n, end: 5n }));
			expect(await readGroups(clock, reader, 2)).toEqual([4n, 5n]);
			if (widened) {
				reader.update(keys({ start: 4n }));
				await clock.advance(SECOND);
				reader.update(keys({ start: 4n, end: 5n }));
				await clock.advance(SECOND);
			}
			const fetching = chain.viewers[1].track("video").fetchGroup(3n);
			fetching.catch(() => {});
			await clock.advance(Duration.millis(200));
			reader.close();
			const group = await clock.drive(timeout(STALL, fetching));
			expect(group.start).toBe(3n);
			const frame = await clock.drive(timeout(STALL, group.readFrame()));
			expect(dec.decode(frame?.payload)).toBe("payload");
		} finally {
			requests.close();
			await chain.close();
		}
	},
);

/** Write group `key` as a small frame and two large ones, `payload(index)` each. */
function writeHeavy(track: Producer, key: number): void {
	const group = track.appendGroup({ payload: payload(0), timestamp: Timestamp.fromMillis(key) });
	for (const index of [1, 2]) group.writeFrame({ payload: payload(index), timestamp: Timestamp.fromMillis(key) });
	group.finishAt(BigInt(key) + 1n);
}

const HEAVY = 8192;
const payload = (index: number) => new Uint8Array(index === 0 ? 16 : HEAVY).fill(index + 1);

/** Fetch the first `limit` frames of group `key`, or all of it, returning each frame's size. */
async function fetchSizes(remote: BroadcastConsumer, key: bigint, frameLimit?: number) {
	const group = await timeout(STALL, remote.track("video").fetchGroup(key, { frameLimit }));
	const sizes: number[] = [];
	for (;;) {
		const frame = await timeout(STALL, group.readFrame());
		if (!frame) break;
		expect(frame.payload).toEqual(payload(sizes.length));
		sizes.push(frame.payload.length);
	}
	expect(group.done).toBe(true);
	expect(await timeout(STALL, group.closed)).toBeNull();
	return sizes;
}

// A frame limit crosses the relay, so the publisher sends the first frame alone, and the slice the
// relay got never stands in for the group: a later fetch of all of it, or of more, asks again.
// Mirrors the Rust `a_frame_limit_crosses_the_relay`.
test.each(["session", "front"] as const)("fetch fanout: a frame limit crosses the relay, via %s", async (via) => {
	using clock = manual();
	const chain = await fanned(0, 1, via);
	try {
		for (let key = 0; key < 3; key++) writeHeavy(chain.track, key);
		expect(await clock.drive(fetchSizes(chain.viewers[0], 1n, 1))).toEqual([16]);
		await clock.advance(SECOND);
		expect(chain.subscribes()).toHaveLength(1);
		expect(chain.sizes()).toHaveLength(1);
		expect(chain.sizes()[0]).toBeLessThan(HEAVY);

		expect(await clock.drive(fetchSizes(chain.viewers[0], 1n, 2))).toEqual([16, HEAVY]);
		await clock.advance(SECOND);
		expect(chain.sizes()[1]).toBeGreaterThan(HEAVY);
		expect(chain.sizes()[1]).toBeLessThan(2 * HEAVY);

		expect(await clock.drive(fetchSizes(chain.viewers[0], 1n))).toEqual([16, HEAVY, HEAVY]);
		await clock.advance(SECOND);
		expect(chain.sizes()[2]).toBeGreaterThan(2 * HEAVY);
	} finally {
		await chain.close();
	}
});

// An open subscription brings whole groups, so a limited fetch of one it does not hold asks on its own.
test("fetch fanout: a limited fetch never fills through an open subscription", async () => {
	using clock = manual();
	const chain = await fanned(0, 1);
	try {
		for (let key = 0; key < 3; key++) writeHeavy(chain.track, key);
		const live = chain.viewers[0].track("video").subscribe();
		expect((await clock.drive(timeout(STALL, live.recvGroup())))?.start).toBe(2n);
		await clock.advance(SECOND);
		const before = chain.sizes().length;

		expect(await clock.drive(fetchSizes(chain.viewers[0], 0n, 1))).toEqual([16]);
		await clock.advance(SECOND);
		const fetched = chain.sizes().slice(before);
		expect(fetched).toHaveLength(1);
		expect(fetched[0]).toBeLessThan(HEAVY);
		live.close();
	} finally {
		await chain.close();
	}
});

// Concurrent fetches share a stream only where it brings all either asked for.
test("fetch fanout: a whole fetch never joins one limited to the first frames", async () => {
	using clock = manual();
	const chain = await fanned(0, 1);
	try {
		for (let key = 0; key < 2; key++) writeHeavy(chain.track, key);
		const [first, whole] = await clock.drive(
			Promise.all([fetchSizes(chain.viewers[0], 0n, 1), fetchSizes(chain.viewers[0], 0n)]),
		);
		expect(first).toEqual([16]);
		expect(whole).toEqual([16, HEAVY, HEAVY]);
	} finally {
		await chain.close();
	}
});

// A group a limited fetch names before it is written is waited for, as a whole one is.
test("fetch fanout: a limited fetch waits for a group yet to be written", async () => {
	using clock = manual();
	const chain = await fanned(0, 1);
	try {
		writeHeavy(chain.track, 0);
		const fetching = fetchSizes(chain.viewers[0], 1n, 1);
		await clock.advance(SECOND);
		writeHeavy(chain.track, 1);
		expect(await clock.drive(fetching)).toEqual([16]);
	} finally {
		await chain.close();
	}
});

// A wire that asks for no part of a group brings all of it, and the reader still stops at its limit.
test("fetch fanout: a limited fetch over a lite-06 upstream reads no further", async () => {
	using clock = manual();
	const chain = await fanned(0, 1, "session", ALPN_06);
	try {
		for (let key = 0; key < 2; key++) writeHeavy(chain.track, key);
		expect(await clock.drive(fetchSizes(chain.viewers[0], 0n, 1))).toEqual([16]);
		expect(await clock.drive(fetchSizes(chain.viewers[0], 1n))).toEqual([16, HEAVY, HEAVY]);
	} finally {
		await chain.close();
	}
});
