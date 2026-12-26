// A subscriber widening its max age over the wire gets the cached groups the publisher skipped
// as stale, including those below where SUBSCRIBE_START resolved, and never one twice.

import { expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import { useManualClock } from "../clock.test-util.ts";
import { accept, connect } from "../connection/index.ts";
import { defined } from "../defined.test-util.ts";
import { createMockTransportPair } from "../mock.ts";
import { Producer as OriginProducer } from "../origin.ts";
import * as Path from "../path.ts";
import { withMax } from "../subscription.test-util.ts";
import { Timescale, Timestamp } from "../time.ts";
import type { Subscriber as TrackSubscriber } from "../track.ts";
import { wireOf } from "../wire.ts";
import { ALPN_06, ALPN_07 } from "./version.ts";

const manual = useManualClock();

const url = new URL("https://localhost:4443/test");

/** The next `count` groups `reader` hands out, in sequence order. */
async function received(reader: TrackSubscriber, count: number): Promise<bigint[]> {
	const got: bigint[] = [];
	while (got.length < count) {
		const group = await reader.recvGroup();
		if (!group) throw new Error("the track ended");
		got.push(group.start);
	}
	return got.sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));
}

// What the subscriber reads after widening its own max age. Mirrors the Rust
// `a_widened_reader_gets_what_was_skipped`.
async function chain(alpn: typeof ALPN_06 | typeof ALPN_07) {
	const pair = createMockTransportPair(alpn);
	const origin = new OriginProducer();
	const publication = origin.route(Path.from("room"));
	const broadcast = publication.broadcast;
	const producer = defined(broadcast.createTrack("video", { timescale: Timescale.SECOND, maxAge: null }));
	// One group per second, keyed by its frame 0, so a budget picks how far back a reader reaches.
	for (let key = 0; key < 10; key++) {
		producer
			.appendGroup({ payload: new Uint8Array([key]), timestamp: new Timestamp(key, Timescale.SECOND) })
			.finish();
	}

	const [client, server] = await Promise.all([
		connect({ url, transport: pair.client }),
		accept({ transport: pair.server, url, publish: origin.consume() }),
	]);
	const remote = wireOf(client).consume(Path.from("room"));
	return {
		producer,
		remote,
		wire: pair.server,
		close() {
			remote.close();
			broadcast.close();
			origin.close();
			client.abort();
			server.abort();
		},
	};
}

for (const alpn of [ALPN_06, ALPN_07] as const) {
	test(`a widened reader gets what was skipped on ${alpn}`, async () => {
		using _clock = manual();
		const { producer, remote, close } = await chain(alpn);
		const reader = remote.track("video").subscribe(withMax({ delay: { max: Duration.millis(2500) } }));
		expect(await received(reader, 4)).toEqual([6n, 7n, 8n, 9n]);
		reader.update(withMax({ delay: { max: Duration.millis(6500) } }));
		expect(await received(reader, 4)).toEqual([2n, 3n, 4n, 5n]);
		producer.finish();
		producer.close();
		expect(await reader.recvGroup()).toBeUndefined();
		reader.close();
		close();
	});
}

// The end bounds what is delivered, not what ages it: 2.5 s behind group 9 leaves group 6 and up.
test("a bounded live join expires against newer groups beyond its end", async () => {
	using _clock = manual();
	const { remote, close } = await chain(ALPN_07);
	const track = remote.track("video");
	const live = track.subscribe(withMax({ delay: { max: Duration.millis(2500) } }));
	expect(await received(live, 4)).toEqual([6n, 7n, 8n, 9n]);
	const bounded = track.subscribe(withMax({ ranges: [{ end: 7n }], delay: { max: Duration.millis(2500) } }));
	expect(await received(bounded, 2)).toEqual([6n, 7n]);
	expect(await bounded.recvGroup()).toBeUndefined();
	bounded.close();
	live.close();
	close();
});

for (const history of [false, true]) {
	for (const reversed of [false, true]) {
		test(`shared recovery lands one group at a time, history=${history}, reversed=${reversed}`, async () => {
			using clock = manual();
			const { remote, wire, close, producer } = await chain(ALPN_07);
			const track = remote.track("video");
			const reader = track.subscribe(withMax({ delay: { max: Duration.millis(2500) } }));
			expect(await received(reader, 4)).toEqual([6n, 7n, 8n, 9n]);
			wire.holdUnis();
			reader.update(withMax({ delay: { max: Duration.millis(4500) } }));
			const first = received(reader, 2);
			await clock.advance(Duration.ZERO);
			expect(wire.heldUnis()).toBeGreaterThan(0);
			const other = track.subscribe(
				history ? { ranges: [{ start: 0n, end: 5n }] } : withMax({ delay: { max: Duration.millis(6500) } }),
			);
			const shared = received(other, history ? 6 : 8);
			await clock.advance(Duration.ZERO);
			while (wire.heldUnis()) {
				if (reversed) wire.releaseNewestUni();
				else wire.releaseOldestUni();
				await clock.advance(Duration.ZERO);
			}
			wire.release();
			producer.finish();
			producer.close();
			expect(await first).toEqual([4n, 5n]);
			expect(await shared).toEqual(history ? [0n, 1n, 2n, 3n, 4n, 5n] : [2n, 3n, 4n, 5n, 6n, 7n, 8n, 9n]);
			expect(await reader.recvGroup()).toBeUndefined();
			expect(await other.recvGroup()).toBeUndefined();
			reader.close();
			other.close();
			close();
		});
	}
}

for (const alpn of [ALPN_06, ALPN_07]) {
	test(`a widened maxDelay recovers the groups reported stale on ${alpn}`, async () => {
		// Staleness also reads the wall clock, so a loaded host stalling past a budget between steps
		// would expire groups the media clock keeps; a frozen one leaves only the media to judge.
		using _clock = manual();
		const pair = createMockTransportPair(alpn);
		const origin = new OriginProducer();
		const publication = origin.route(Path.from("room"));
		const broadcast = publication.broadcast;
		const producer = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
		// A group keyed by the millisecond it starts at.
		const write = (millis: number) => {
			producer
				.appendGroup({ payload: new Uint8Array([millis / 1000]), timestamp: Timestamp.fromMillis(millis) })
				.finish();
		};
		write(0);

		const [client, server] = await Promise.all([
			connect({ url, transport: pair.client }),
			accept({ transport: pair.server, url, publish: origin.consume() }),
		]);
		const remote = wireOf(client).consume(Path.from("room"));
		const reader = remote.track("video").subscribe(withMax({ delay: { max: Duration.millis(1500) } }));
		expect(await received(reader, 1)).toEqual([0n]);
		// Groups 1 and 2 reach 2s and 3s, at least 1.5s behind the 6s edge, so they are reported
		// stale after SUBSCRIBE_START.
		for (const millis of [1000, 2000, 3000, 6000]) write(millis);
		expect(await received(reader, 2)).toEqual([3000n, 6000n]);

		reader.update(withMax({ delay: { max: Duration.millis(10_000) } }));
		expect(await received(reader, 2)).toEqual([1000n, 2000n]);
		producer.finish();
		producer.close();
		expect(await reader.recvGroup()).toBeUndefined();

		reader.close();
		remote.close();
		broadcast.close();
		origin.close();
		client.abort();
		server.abort();
	});
}

test("a widening recovers the stale groups for a bounded lite-07 reader", async () => {
	using _clock = manual();
	const pair = createMockTransportPair(ALPN_07);
	const origin = new OriginProducer();
	const publication = origin.route(Path.from("room"));
	const broadcast = publication.broadcast;
	const producer = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	// A group keyed by the millisecond it starts at.
	const write = (millis: number) => {
		producer
			.appendGroup({ payload: new Uint8Array([millis / 1000]), timestamp: Timestamp.fromMillis(millis) })
			.finish();
	};
	write(0);

	const [client, server] = await Promise.all([
		connect({ url, transport: pair.client }),
		accept({ transport: pair.server, url, versions: ["moq-lite-07"], publish: origin.consume() }),
	]);
	const remote = wireOf(client).consume(Path.from("room"));
	// A live join reaching back to the oldest group, through group 4: a time start would be history,
	// which never goes stale.
	const ranges = [{ end: 6000n }];
	const reader = remote.track("video").subscribe(withMax({ delay: { max: Duration.millis(1500) }, ranges }));
	expect(await received(reader, 1)).toEqual([0n]);
	// Groups 1 and 2 are reported stale after SUBSCRIBE_START.
	for (const millis of [1000, 2000, 3000, 6000]) write(millis);
	expect(await received(reader, 2)).toEqual([3000n, 6000n]);

	// The widened reader asks for them with a request of its own.
	reader.update(withMax({ delay: { max: Duration.millis(10_000) }, ranges }));
	expect(await received(reader, 2)).toEqual([1000n, 2000n]);
	producer.finish();

	reader.close();
	remote.close();
	broadcast.close();
	origin.close();
	client.abort();
	server.abort();
});

/** Collects every group `reader` hands out without holding up the clock. */
function collect(reader: TrackSubscriber) {
	const got: bigint[] = [];
	void (async () => {
		for (let group = await reader.recvGroup(); group; group = await reader.recvGroup()) got.push(group.start);
	})();
	/** What arrived since the last call, in sequence order. */
	return () => got.splice(0).sort((a, b) => Number(a - b));
}

/** A lite-07 link to a publisher whose groups are keyed by the millisecond they start at. */
async function millis() {
	const pair = createMockTransportPair(ALPN_07);
	const origin = new OriginProducer();
	const broadcast = origin.route(Path.from("room")).broadcast;
	const producer = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	const [client, server] = await Promise.all([
		connect({ url, transport: pair.client }),
		accept({ transport: pair.server, url, publish: origin.consume() }),
	]);
	const remote = wireOf(client).consume(Path.from("room"));
	return {
		track: remote.track("video"),
		write(...starts: number[]) {
			for (const at of starts) {
				producer.appendGroup({ payload: new Uint8Array([1]), timestamp: Timestamp.fromMillis(at) }).finish();
			}
		},
		close() {
			remote.close();
			broadcast.close();
			origin.close();
			client.abort();
			server.abort();
		},
	};
}

// Groups upstream gives up as SUBSCRIBE_OLD under a live join's max delay come back once the join
// widens, though the reader handed out a group above them and folded what lies below since. Mirrors
// the Rust `a_widened_reader_gets_an_old_group_it_folded_past`.
for (const [max, want] of [
	[undefined, [1000n, 2000n]],
	[60_000, [1000n, 2000n]],
	// Group 1000 ends 14 s behind the edge, group 2000 ends 13 s.
	[13_500, [2000n]],
	// No wider than what gave them up.
	[1500, []],
	[1000, []],
] as const) {
	test(`a widened reader gets the old groups it folded past, max=${max}`, async () => {
		using clock = manual();
		const { track, write, close } = await millis();
		write(0);
		const reader = track.subscribe(withMax({ delay: { max: Duration.millis(1500) } }));
		const take = collect(reader);
		await clock.advance(Duration.millis(10));
		expect(take()).toEqual([0n]);
		// Reported stale after SUBSCRIBE_START, above where the join started.
		write(1000, 2000, 3000, 7000);
		await clock.advance(Duration.millis(10));
		expect(take()).toEqual([3000n, 7000n]);
		// Past the budget of both, so handing out the next folds what lies below 3000.
		for (const at of [15_000, 16_000]) {
			write(at);
			await clock.advance(Duration.millis(10));
			expect(take()).toEqual([BigInt(at)]);
		}
		reader.update(withMax({ delay: { max: max === undefined ? null : Duration.millis(max) } }));
		await clock.advance(Duration.millis(10));
		expect(take()).toEqual([...want]);
		reader.close();
		close();
	});
}
