// A subscriber widening its max age over the wire gets the cached groups the publisher skipped
// as stale, including those below where SUBSCRIBE_START resolved, and never one twice.

import { expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import { accept, connect } from "../connection/index.ts";
import { defined } from "../defined.test-util.ts";
import { createMockTransportPair, manual } from "../mock.ts";
import { Producer as OriginProducer } from "../origin.ts";
import * as Path from "../path.ts";
import { withMax } from "../subscription.test-util.ts";
import { Timescale, Timestamp } from "../time.ts";
import type { Subscriber as TrackSubscriber } from "../track.ts";
import { wireOf } from "../wire.ts";
import { ALPN_06, ALPN_07_WIP, Version } from "./version.ts";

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
for (const [version, alpn] of [
	[Version.DRAFT_06, ALPN_06],
	[Version.DRAFT_07, ALPN_07_WIP],
] as const) {
	test(`a widened reader gets what was skipped on ${alpn}`, async () => {
		// Staleness also reads the wall clock, so a loaded host stalling past a budget between steps
		// would expire groups the media clock keeps; a frozen one leaves only the media to judge.
		using _clock = manual();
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
			accept({ transport: pair.server, url, version, publish: origin.consume() }),
		]);
		const remote = wireOf(client).consume(Path.from("room"));
		// Group 5 ends at 6s, a full 3s behind the 9s edge.
		const reader = remote.track("video").subscribe(withMax({ delay: { max: Duration.millis(2500) } }));
		expect(await received(reader, 4)).toEqual([6n, 7n, 8n, 9n]);

		reader.update(withMax({ delay: { max: Duration.millis(6500) } }));
		// Lite-07 starts the join at the oldest group, naming the groups the narrow max expired old, so
		// the widened reader asks for them again. A lite-06 hop carries only the max, so the join reaches
		// back to the oldest group and takes the publisher's re-offer, which the publisher judges.
		// Lite-07's recovery lands its groups oldest first, and this reader hands out each as it lands,
		// before the next one bounds its reach, where Rust's takes them together and finds 0 and 1 stale
		// (https://github.com/moq-dev/moq/issues/10346): asserted, so a fix shows up here.
		const widened = version === Version.DRAFT_07 ? [0n, 1n, 2n, 3n, 4n, 5n] : [2n, 3n, 4n, 5n];
		expect(await received(reader, widened.length)).toEqual(widened);
		// Ending the track flushes anything else the publisher would send: nothing, not even a repeat.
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

for (const [version, alpn] of [
	[Version.DRAFT_06, ALPN_06],
	[Version.DRAFT_07, ALPN_07_WIP],
] as const) {
	const recovers = version === Version.DRAFT_07;
	test(`a widened maxDelay ${recovers ? "recovers" : "keeps dropped"} the groups reported stale on ${alpn}`, async () => {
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
			accept({ transport: pair.server, url, version, publish: origin.consume() }),
		]);
		const remote = wireOf(client).consume(Path.from("room"));
		const reader = remote.track("video").subscribe(withMax({ delay: { max: Duration.millis(1500) } }));
		expect(await received(reader, 1)).toEqual([0n]);
		// Groups 1 and 2 reach 2s and 3s, at least 1.5s behind the 6s edge, so they are reported
		// stale after SUBSCRIBE_START.
		for (const millis of [1000, 2000, 3000, 6000]) write(millis);
		expect(await received(reader, 2)).toEqual([3000n, 6000n]);

		// A lite-07 stale drop holds only for a budget no wider than the one it was judged under, so the
		// widened reader asks for the groups with a request of its own; earlier versions' drops are
		// final for every reader.
		reader.update(withMax({ delay: { max: Duration.millis(10_000) } }));
		if (recovers) expect(await received(reader, 2)).toEqual([1000n, 2000n]);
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
	const pair = createMockTransportPair(ALPN_07_WIP);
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
		accept({ transport: pair.server, url, version: Version.DRAFT_07, publish: origin.consume() }),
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
