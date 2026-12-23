// A relay whose live readers folded, or which forgot, what a wider reader asks back hands it over
// rather than leaving an ordered reader waiting until the track ends. Mirrors
// rs/moq-net/tests/integration/forgotten_skip.rs.

import { expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import type { Consumer as BroadcastConsumer } from "../broadcast.ts";
import * as cache from "../cache.ts";
import { useManualClock } from "../clock.test-util.ts";
import { accept, connect } from "../connection/index.ts";
import { defined } from "../defined.test-util.ts";
import { hooks } from "../internal.ts";
import { createMockTransportPair } from "../mock.ts";
import { Producer as OriginProducer } from "../origin.ts";
import * as Path from "../path.ts";
import { withMax } from "../subscription.test-util.ts";
import { Timescale, Timestamp } from "../time.ts";
import { ALPN_07 } from "./version.ts";

const manual = useManualClock();

const url = new URL("https://localhost:4443/test");
const path = Path.from("room");

// Milliseconds between groups, whose keys are their media time.
const INTERVAL = 3_000;
// The first group, and the first one read back.
const FIRST = 60_000;
const WIDE = FIRST + 2 * INTERVAL;

// Both relays follow the live edge under a budget that folds the history behind it.
const LIVE = withMax({
	ranges: [{ start: { live: { min: Duration.ZERO, max: Duration.ZERO } } }],
	delay: { max: Duration.millis(500) },
});
const HISTORY = withMax({ ranges: [{ start: BigInt(WIDE) }], delay: { max: null }, order: "ascending" });

test.each([
	// Relay 0 still caches the whole history, and asks its publisher for none of it.
	["folded", 4, 0],
	// Relay 0's idle window passed over the early groups and the skips between them.
	["forgot", 16, 1],
	["forgot", 40, 1],
])("an ordered reader passes a skip its relay %s after %i groups", async (_, groups, asks) => {
	using clock = manual();
	const upstream = createMockTransportPair(ALPN_07);
	const downstream = createMockTransportPair(ALPN_07);
	// A JS relay serves what it receives through a claim of its own.
	const [source, received, relayed, viewer] = Array.from({ length: 4 }, () => new OriginProducer());
	const sessions = await Promise.all([
		connect({ url, transport: upstream.client, publish: source.consume() }),
		accept({ transport: upstream.server, url, consume: received }),
		connect({ url, transport: downstream.client, publish: relayed.consume() }),
		accept({ transport: downstream.server, url, consume: viewer }),
	]);

	const broadcast = source.route(path).broadcast;
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	hooks.poolTrack(track, new cache.Pool({}));
	let newest = FIRST - INTERVAL;
	// Append the next group, which skips every key since the last, and let it land.
	const beat = async () => {
		newest += INTERVAL;
		track.appendGroup({ payload: new Uint8Array(1), timestamp: Timestamp.fromMillis(newest) }).finish();
		await clock.advance(Duration.millis(INTERVAL));
	};
	await beat();

	const routed = async (origin: OriginProducer) => {
		const request = origin.consume().request(path);
		while (!request.active.peek()) await clock.drive(request.active.changed());
		return { request, front: defined<BroadcastConsumer>(request.active.peek()) };
	};
	const relay = await routed(received);
	const feed = relay.front.track("video").subscribe(LIVE);
	for (let i = 0; i < groups; i++) await beat();

	const claim = relayed.claim(path);
	const serving = (async () => {
		for await (const request of claim.requested()) request.serve(relay.front.clone());
	})();
	await clock.advance(Duration.ZERO);
	const remote = await routed(viewer);
	const live = remote.front.track("video").subscribe(LIVE);
	const following = (async () => {
		for (let group = await live.recvGroup(); group; group = await live.recvGroup()) group.close();
	})();
	for (let i = 0; i < 4; i++) await beat();

	const streams = () => upstream.server.sendStreams.bidi.length;
	const before = streams();
	const wide = remote.front.track("video").subscribe(HISTORY);
	const got: bigint[] = [];
	const reading = (async () => {
		const ordered = wide.ordered();
		for (let group = await ordered.nextGroup(); group; group = await ordered.nextGroup()) {
			got.push(group.start);
			group.close();
		}
	})();
	await beat();
	await beat();

	const want: bigint[] = [];
	for (let key = WIDE; key <= newest; key += INTERVAL) want.push(BigInt(key));
	expect(got).toEqual(want);
	// One recovery takes the whole history, never one per gap.
	expect(streams() - before).toBe(asks);

	wide.close();
	live.close();
	feed.close();
	await Promise.all([reading, following]);
	claim.close();
	await serving;
	for (const { request } of [relay, remote]) request.close();
	broadcast.close();
	for (const session of sessions) session.abort();
	for (const origin of [source, received, relayed, viewer]) origin.close();
});
