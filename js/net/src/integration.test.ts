import { afterEach, expect, mock, onTestFinished, spyOn, test } from "bun:test";
import { Duration, now, yieldNow } from "@moq/clock";
import type { Manual } from "@moq/clock/test";
import { Session as Qmux } from "@moq/qmux";
import { Signal } from "@moq/signals";
import type * as Announce from "./announced.ts";
import { Allocator } from "./bandwidth.ts";
import { type Consumer as BroadcastConsumer, Producer as BroadcastProducer } from "./broadcast.ts";
import { useManualClock } from "./clock.test-util.ts";
import {
	type AcceptProps,
	accept as acceptSession,
	Connection,
	type ConnectProps,
	connect as connectSession,
	type Session,
} from "./connection/index.ts";
import { defined } from "./defined.test-util.ts";
import {
	FrameTooLarge,
	SessionCode,
	SessionError,
	StreamCode,
	StreamCredit,
	StreamError,
	TooFarBehind,
} from "./error.ts";
import type { Consumer as GroupConsumer } from "./group.ts";
import * as Ietf from "./ietf/index.ts";
import { Publisher as IetfPublisher } from "./ietf/publisher.ts";
import { RequestError } from "./ietf/request.ts";
import { refuse as refuseRequest } from "./ietf/request_stream.ts";
import { hooks } from "./internal.ts";
import * as Lite from "./lite/index.ts";
import { Publisher as LitePublisher } from "./lite/publisher.ts";
import { Routed } from "./lite/routed.ts";
import { createMockTransportPair, frameText, settlesWithin, textFrame, waitFor } from "./mock.ts";
import type { Consumer as OriginConsumer } from "./origin.ts";
import { Producer as OriginProducer } from "./origin.ts";
import * as Path from "./path.ts";
import { Front } from "./resume.ts";
import { Reader, Stream } from "./stream.ts";
import { everyRange, LATEST, topPolicy, withMax } from "./subscription.test-util.ts";
import { Timescale, Timestamp } from "./time.ts";
import type { Position, Subscription, Producer as TrackProducer } from "./track.ts";
import { unwanted } from "./util/demand.ts";
import { MAX_FRAME_BYTES, SEGMENT_BYTES } from "./util/limits.ts";
import { withTimeout } from "./util/timeout.ts";
import { wireOf } from "./wire.ts";

const manual = useManualClock();

function publish(origin: OriginProducer, path: Path.Valid) {
	const broadcastRoute = origin.route(path);
	const broadcast = broadcastRoute.broadcast;
	return broadcast;
}

const url = new URL("https://localhost:4443/test");

function connect(url: URL, props: Omit<ConnectProps, "url"> = {}): Promise<Session> {
	return connectSession({ url, ...props });
}

function accept(
	transport: WebTransport,
	url: URL,
	props: Omit<AcceptProps, "transport" | "url"> = {},
): Promise<Session> {
	return acceptSession({ transport, url, ...props });
}

/**
 * Have every peer refuse announce requests for the rest of the test, the way a relay without
 * discovery does. Returns how many it has refused so far.
 */
function withoutDiscovery(): () => number {
	let refused = 0;
	const refuse = async () => {
		refused++;
		throw new Error("discovery unsupported");
	};
	spyOn(LitePublisher.prototype, "runAnnounce").mockImplementation(refuse);
	// Every draft answers on the request's own stream; the refusal codes match across them.
	spyOn(IetfPublisher.prototype, "runSubscribeNamespace").mockImplementation((_msg, stream) => {
		refused++;
		return refuseRequest(stream, Ietf.Version.DRAFT_18, "subscribe_namespace", {
			condition: "not_supported",
			reasonPhrase: "discovery unsupported",
		});
	});
	return () => refused;
}

afterEach(() => mock.restore());

/** The table's route for `path` once its sessions report their initial routes, cloned because a request only borrows. */
async function routed(origin: OriginConsumer, path: Path.Valid): Promise<BroadcastConsumer> {
	const request = origin.request(path);
	const front = defined(await waitFor(request.active, (front) => front !== undefined));
	// The handle is the request's logical front, which ends with the request, so the request
	// stays open for the test.
	return front.clone();
}

async function runPublishSubscribeFlow(protocol: string, versions?: string[]) {
	const pair = createMockTransportPair(protocol);
	const origin = new OriginProducer();

	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { versions, publish: origin.consume() }),
	]);

	// Server publishes a broadcast
	const broadcast = publish(origin, Path.from("test"));
	const prefixedBroadcast = publish(origin, Path.from("root/child"));

	// Serve every requested "video" track. On lite-05+ a subscribe is preceded by
	// a TRACK info lookup, which the publisher answers by requesting the track too,
	// so more than one request can arrive; the publisher must accept() each.
	let served = 0;
	const serving = (async () => {
		for (;;) {
			const req = await wireOf(broadcast).requested();
			if (!req) break;
			if (req.name !== "video") {
				req.reject(new Error(`unexpected track: ${req.name}`));
				continue;
			}
			served++;
			req.accept({ timescale: Timescale.MILLI }).writeFrame(textFrame("hello"));
		}
	})();

	// Client discovers announced broadcast
	const announced = client.wireRoutes();
	const entry = await announced.next();
	if (!entry) throw new Error("expected entry");
	expect(entry.prefix).toBe("test" as Path.Valid);
	expect(entry.kind).toBe("start");

	// Scoped discovery only echoes the suffix on the wire, but presents the whole path.
	const prefixed = client.wireRoutes(Path.from("root"));
	const prefixedEntry = await prefixed.next();
	if (!prefixedEntry) throw new Error("expected prefixed entry");
	expect(prefixedEntry.prefix).toBe("root/child" as Path.Valid);
	expect(prefixedEntry.kind).toBe("start");

	// Client consumes the broadcast and subscribes to a track
	const remote = wireOf(client).consume(Path.from("test"));
	const track = remote.track("video").subscribe().ordered();

	// Client reads data
	const data = await track.readFrame().then(frameText);
	expect(data).toBe("hello");
	expect(served).toBeGreaterThan(0);

	// Cleanup
	broadcast.close();
	prefixedBroadcast.close();
	await serving;
	announced.close();
	prefixed.close();
	remote.close();
	client.abort();
	server.abort();
}

test("integration: lite draft-01", async () => {
	await runPublishSubscribeFlow("", ["moq-lite-01"]);
});

test("integration: lite draft-02", async () => {
	await runPublishSubscribeFlow("", ["moq-lite-02"]);
});

test("integration: lite draft-03", async () => {
	await runPublishSubscribeFlow(Lite.ALPN_03);
});

test("integration: lite draft-05", async () => {
	// Exercises AnnounceOk: the announce flow only completes if the subscriber
	// reads the publisher's AnnounceOk before the initial Announce messages.
	await runPublishSubscribeFlow(Lite.ALPN_05);
});

test("integration: lite subscription options and updates reach the publisher", async () => {
	const pair = createMockTransportPair(Lite.ALPN_07);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const broadcast = publish(origin, Path.from("test"));

	let resolveProducer: ((producer: TrackProducer) => void) | undefined;
	const accepted = new Promise<TrackProducer>((resolve) => {
		resolveProducer = resolve;
	});
	const serving = (async () => {
		for (;;) {
			const request = await wireOf(broadcast).requested();
			if (!request) return;
			const producer = request.accept({ timescale: Timescale.MILLI });
			// The TRACK lookup opens the request and the SUBSCRIBE joins it, so its options land after.
			const check = (subscription = producer.subscription.peek()) => {
				if (subscription?.ranges?.[0]?.start === 1n) resolveProducer?.(producer);
			};
			check();
			producer.subscription.subscribe(check);
		}
	})();

	const remote = wireOf(client).consume(Path.from("test"));
	// A floor of group 1.
	const subscriber = remote.track("video").subscribe(
		withMax({
			priority: 3,
			delay: { max: Duration.millis(250) },
			ranges: [{ start: 1n, end: 8n }],
		}),
	);
	const producer = await accepted;
	expect(producer.subscription.peek()).toEqual(
		withMax({
			priority: 3,
			delay: { max: Duration.millis(250) },
			order: "descending",
			ranges: [{ start: 1n, end: 8n }],
		}),
	);

	const updated = producer.subscription.changed();
	subscriber.update(
		withMax({
			priority: 8,
			delay: { max: Duration.millis(500) },
			ranges: [{ start: 2n, end: 11n }],
		}),
	);
	expect(await updated).toEqual(
		withMax({
			priority: 8,
			delay: { max: Duration.millis(500) },
			order: "descending",
			ranges: [{ start: 2n, end: 11n }],
		}),
	);

	subscriber.close();
	remote.close();
	broadcast.close();
	await serving;
	client.abort();
	server.abort();
});

// moq-transport has no field for a subscriber budget, so the publisher's own policy bounds it.
test.each([Ietf.ALPN.DRAFT_22])("integration: %s carries no subscriber max age", async (alpn) => {
	const pair = createMockTransportPair(alpn);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const broadcast = publish(origin, Path.from("test"));
	const accepted = (async () => {
		const request = await wireOf(broadcast).requested();
		if (!request) throw new Error("no request");
		return request.accept({ timescale: Timescale.MILLI });
	})();

	const remote = wireOf(client).consume(Path.from("test"));
	const subscriber = remote
		.track("video")
		.subscribe({ ranges: [{ start: { live: { min: null, max: Duration.millis(250) } } }] });
	const producer = await accepted;
	// A live join at the latest group, whatever the reader's max age: the wire has none to carry.
	expect(producer.subscription.peek()?.ranges).toEqual([LATEST]);

	subscriber.close();
	remote.close();
	broadcast.close();
	origin.close();
	client.abort();
	server.abort();
});

test("integration: lite carries a fractional live max as a whole millisecond", async () => {
	const pair = createMockTransportPair(Lite.ALPN_05);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const broadcast = publish(origin, Path.from("test"));

	let resolveProducer: ((producer: TrackProducer) => void) | undefined;
	const accepted = new Promise<TrackProducer>((resolve) => {
		resolveProducer = resolve;
	});
	const serving = (async () => {
		for (;;) {
			const request = await wireOf(broadcast).requested();
			if (!request) return;
			const producer = request.accept({ timescale: Timescale.MILLI });
			// The TRACK lookup opens the request and the SUBSCRIBE joins it, so its options land after.
			const check = (subscription = producer.subscription.peek()) => {
				if (typeof subscription?.ranges?.[0]?.start === "object") resolveProducer?.(producer);
			};
			check();
			producer.subscription.subscribe(check);
		}
	})();

	const remote = wireOf(client).consume(Path.from("test"));
	// A varint cannot encode 38.75, so an unrounded value fails the SUBSCRIBE outright and
	// nothing resubscribes. The publisher must see the budget rounded up instead: lite-05 carries
	// the live join as no start under its one max age, which takes every group within it.
	const live = (min: Duration | null, max: number) => ({
		ranges: [{ start: { live: { min, max: Duration.millis(max) } } }],
	});
	const subscriber = remote.track("video").subscribe(live(Duration.ZERO, 38.75));

	// A failed subscribe never reaches the publisher, so race its closure to report the
	// encode error rather than block until the suite times out.
	const failed = Promise.resolve(subscriber.closed).then<never>((err) => {
		throw err ?? new Error("subscription closed before the publisher saw it");
	});

	const producer = await Promise.race([accepted, failed]);
	expect(producer.subscription.peek()?.ranges).toEqual(live(null, 39).ranges);

	const updated = producer.subscription.changed();
	subscriber.update(live(Duration.ZERO, 500.25));
	expect((await Promise.race([updated, failed]))?.ranges).toEqual(live(null, 501).ranges);

	subscriber.close();
	remote.close();
	broadcast.close();
	await serving;
	origin.close();
	client.abort();
	server.abort();
});

test("integration: lite applies initial and updated group bounds", async () => {
	using clock = manual();
	const GROUP_COUNT = 6n;
	const INITIAL_START_GROUP = 1n;
	const INITIAL_END_GROUP = 3n; // exclusive: groups 1 and 2
	const UPDATED_GROUP = 4n;
	const UPDATED_END_GROUP = 5n; // exclusive: group 4
	const REPLAY_LATENCY_MS = 5000;
	const PENDING_ASSERT_MS = 20;
	const UPDATE_TIMEOUT_MS = 1000;

	const pair = createMockTransportPair(Lite.ALPN_07);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const broadcast = publish(origin, Path.from("test"));
	const producer = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	for (let key = 0n; key < GROUP_COUNT; key++) hooks.appendNext(producer).finish();

	const remote = wireOf(client).consume(Path.from("test"));
	const subscriber = remote
		.track("video")
		.subscribe(
			withMax({
				delay: { max: Duration.millis(REPLAY_LATENCY_MS) },
				ranges: [{ start: INITIAL_START_GROUP, end: INITIAL_END_GROUP - 1n }],
			}),
		)
		.ordered();
	try {
		expect((await subscriber.nextGroup())?.start).toBe(INITIAL_START_GROUP);
		expect((await subscriber.nextGroup())?.start).toBe(INITIAL_END_GROUP - 1n);

		// A bounded read ends once its window is read, as in Rust.
		expect(await subscriber.nextGroup()).toBeUndefined();

		// Replacing the ranges reads on from the same reader, the update going upstream.
		subscriber.update(
			withMax({
				delay: { max: Duration.millis(REPLAY_LATENCY_MS) },
				ranges: [{ start: UPDATED_GROUP, end: UPDATED_END_GROUP - 1n }],
			}),
		);
		const updated = (pending: Promise<unknown>) =>
			withTimeout(pending, Duration.millis(UPDATE_TIMEOUT_MS), "updated group bound timed out");
		expect(((await updated(subscriber.nextGroup())) as { start: bigint } | undefined)?.start).toBe(UPDATED_GROUP);
		expect(await updated(subscriber.nextGroup())).toBeUndefined();

		// An open range parks at the live edge instead, after the open last group its start falls in.
		subscriber.update(
			withMax({
				delay: { max: Duration.millis(REPLAY_LATENCY_MS) },
				ranges: [{ start: GROUP_COUNT }],
			}),
		);
		expect(((await updated(subscriber.nextGroup())) as { start: bigint } | undefined)?.start).toBe(
			GROUP_COUNT - 1n,
		);
		expect(await settlesWithin(subscriber.nextGroup(), clock, Duration.millis(PENDING_ASSERT_MS))).toBe(false);
	} finally {
		subscriber.close();
		remote.close();
		broadcast.close();
		client.abort();
		server.abort();
	}
});

test("integration: lite refuses an empty requested range on open and on update", async () => {
	const GROUP_COUNT = 4;
	const REPLAY_LATENCY_MS = 5000;
	const TIMEOUT_MS = 1000;

	const pair = createMockTransportPair(Lite.ALPN_07);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const broadcast = publish(origin, Path.from("test"));
	// No max age: a zero one, the default, refuses every superseded group a bounded range asks for.
	const producer = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	for (let key = 0; key < GROUP_COUNT; key++) hooks.appendNext(producer).finish();

	const remote = wireOf(client).consume(Path.from("test"));
	const video = remote.track("video");
	try {
		// Bounds that meet cannot go on the wire: the nearest encoding inverts the range. The read
		// of an empty window ends at once, and the copy is refused.
		const empty = video.subscribe(
			withMax({
				delay: { max: Duration.millis(REPLAY_LATENCY_MS) },
				ranges: [{ start: 2n, end: 1n }],
			}),
		);
		expect(await empty.recvGroup()).toBeUndefined();
		expect(
			await withTimeout(Promise.resolve(empty.closed), Duration.millis(TIMEOUT_MS), "empty open never settled"),
		).toHaveProperty("message", "empty subscription range cannot be encoded");
		empty.close();

		// A live subscription whose demand later collapses to nothing fails the same way.
		const live = video
			.subscribe(
				withMax({
					delay: { max: Duration.millis(REPLAY_LATENCY_MS) },
					ranges: [{ start: 1n, end: 1n }],
				}),
			)
			.ordered();
		expect((await live.nextGroup())?.start).toBe(1n);
		live.update(
			withMax({
				delay: { max: Duration.millis(REPLAY_LATENCY_MS) },
				ranges: [{ start: 3n, end: 2n }],
			}),
		);
		expect(await live.nextGroup()).toBeUndefined();
		expect(
			await withTimeout(Promise.resolve(live.closed), Duration.millis(TIMEOUT_MS), "empty update never settled"),
		).toHaveProperty("message", "empty subscription range cannot be encoded");
		live.close();
	} finally {
		remote.close();
		broadcast.close();
		client.abort();
		server.abort();
	}
});

// Lite-07 carries every range, so a sparse request with a live join delivers just its groups, and
// the publisher ends it once they are accounted for.
test("integration: lite-07 serves sparse ranges and a live join", async () => {
	const pair = createMockTransportPair(Lite.ALPN_07);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const broadcast = publish(origin, Path.from("test"));
	const producer = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	for (let key = 0; key < 10; key++) {
		const group = hooks.appendNext(producer);
		group.writeFrame({ payload: new Uint8Array(1), timestamp: Timestamp.fromMillis(key) });
		group.finish();
	}

	const remote = wireOf(client).consume(Path.from("test"));
	try {
		const reader = remote
			.track("video")
			.subscribe({
				ranges: [
					{ start: 1n, end: 2n, order: "ascending" },
					// Group 9, past the end, still ages it: 7 superseded 6 two milliseconds before it.
					{ start: { live: { min: null, max: Duration.millis(2) } }, end: 8n, order: "ascending" },
				],
			})
			.ordered();
		// Covering the ranges ends the subscription upstream, and the read with its window.
		const got: bigint[] = [];
		for (let i = 0; i < 4; i++) got.push((await reader.nextGroup())?.start ?? -1n);
		expect(got).toEqual([1n, 2n, 7n, 8n]);
		expect(await reader.nextGroup()).toBeUndefined();
		reader.close();
	} finally {
		remote.close();
		broadcast.close();
		client.abort();
		server.abort();
	}
});

// A subscriber hears its publisher's answer on a track with no group yet, which nothing else tells from
// groups on their way. moq-lite says nothing of one before lite-07, nor to a live join on it, so its
// first group answers there. Mirrors the Rust `subscribe_answered` tests.
test.each([
	[Lite.ALPN_07, "oldest", true],
	[Lite.ALPN_07, "latest", false],
	[Lite.ALPN_06, "oldest", false],
	[Ietf.ALPN.DRAFT_18, "oldest", true],
	[Ietf.ALPN.DRAFT_22, "oldest", true],
	[Ietf.ALPN.DRAFT_23, "oldest", true],
] as const)("integration: %s answers an empty track read from the %s group: %p", async (alpn, start, says) => {
	const clock = manual();
	const pair = createMockTransportPair(alpn);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);
	const broadcast = publish(origin, Path.from("test"));
	const producer = defined(broadcast.createTrack("audio", { timescale: Timescale.MILLI }));
	const remote = wireOf(client).consume(Path.from("test"));
	try {
		const reader = remote.track("audio").subscribe({ ranges: [start === "oldest" ? {} : LATEST] });
		const empty = reader.answered();
		expect(await settlesWithin(empty, clock, Duration.secs(1))).toBe(says);
		const group = hooks.appendNext(producer);
		group.writeFrame({ payload: new Uint8Array(1), timestamp: Timestamp.fromMillis(0) });
		group.finish();
		expect((await reader.largest())?.group).toBe(0n);
		expect((await empty)?.group).toBe(says ? undefined : 0n);
		expect((await reader.answered())?.group).toBe(0n);
	} finally {
		remote.close();
		broadcast.close();
		client.abort();
		server.abort();
	}
});

// A publisher starts a live join at the latest group at its newest one, which may hold no frame yet and
// so counts neither in the largest it reports nor where the copy resolves the start. The copy keeps
// the publisher's start, so a reader waiting on each group in sequence starts there rather than
// waiting below it for groups that never arrive. Mirrors the Rust
// `an_ordered_reader_starts_at_the_publishers_start_over_a_frameless_newest_group`.
// The newest group lands before the reader asks, as it can under load: a sibling reads it, so the
// reader's own window has yet to settle on it when it asks where it starts.
test("integration: lite-07 starts an ordered read at a live join over a frameless newest group", async () => {
	const pair = createMockTransportPair(Lite.ALPN_07);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const broadcast = publish(origin, Path.from("test"));
	const producer = defined(broadcast.createTrack("video", { maxAge: null }));
	for (let key = 0; key < 5; key++) {
		const group = hooks.appendNext(producer);
		group.writeFrame({ payload: new Uint8Array([key]), timestamp: Timestamp.unscaled(group.start) });
		group.finish();
	}
	const newest = hooks.appendNext(producer);

	const remote = wireOf(client).consume(Path.from("test"));
	const subscription: Subscription = { ranges: [LATEST] };
	const reader = remote.track("video").subscribe(subscription).ordered();
	const sibling = remote.track("video").subscribe(subscription);
	try {
		// Accepting the track subscribes it upstream, whose answer resolves the start.
		await reader.info();
		expect((await sibling.recvGroup())?.start).toBe(5n);
		newest.writeFrame({ payload: new Uint8Array([5]), timestamp: Timestamp.unscaled(newest.start) });
		newest.finish();
		const item = await reader.nextItem();
		expect(item?.kind === "group" ? item.group.start : item).toBe(5n);
	} finally {
		sibling.close();
		reader.close();
		remote.close();
		broadcast.close();
		client.abort();
		server.abort();
	}
});

// A lite-07 copy keeps the start its publisher reported for a live join, but a reader joining live
// once newer groups arrived starts at the live edge, not where the first reader started, even
// after an update that changed no range.
test("integration: lite-07 joins a late live join at the live edge", async () => {
	const pair = createMockTransportPair(Lite.ALPN_07);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const broadcast = publish(origin, Path.from("test"));
	const producer = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	hooks.appendNext(producer).finish();

	const remote = wireOf(client).consume(Path.from("test"));
	const subscription: Subscription = { ranges: [LATEST] };
	const first = remote.track("video").subscribe(subscription);
	let late: ReturnType<typeof first.ordered> | undefined;
	try {
		expect((await first.recvGroup())?.start).toBe(0n);
		for (let key = 1; key <= 3; key++) {
			hooks.appendNext(producer).finish();
			expect((await first.recvGroup())?.start).toBe(BigInt(key));
		}
		// An update that changes no range leaves each report at the edge it joined at.
		first.update(everyRange({ ...subscription }, { priority: 7 }));
		await withTimeout(
			(async () => {
				while (topPolicy(producer.subscription.peek())?.priority !== 7) await yieldNow();
			})(),
			Duration.millis(1000),
			"the update never reached the publisher",
		);
		late = remote.track("video").subscribe(subscription).ordered();
		expect((await late.nextGroup())?.start).toBe(3n);
	} finally {
		late?.close();
		first.close();
		remote.close();
		broadcast.close();
		client.abort();
		server.abort();
	}
});

// A lite-07 publisher keeps a covered bounded subscription open for an update: the read ends
// with its window, the same range reads again from the cache, and a wider one reaches upstream
// for the rest, past a group that never existed. The demand goes with the readers. Mirrors the
// Rust `a_covered_bounded_subscription_stays_open`.
test("integration: lite-07 keeps a covered bounded subscription open", async () => {
	const pair = createMockTransportPair(Lite.ALPN_07);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const broadcast = publish(origin, Path.from("test"));
	const producer = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	for (const key of [0n, 1n, 2n, 4n, 5n]) hooks.createEmpty(producer, key).finish();

	const remote = wireOf(client).consume(Path.from("test"));
	const bounded = (end: bigint) =>
		remote.track("video").subscribe(
			withMax({
				delay: { max: Duration.millis(60_000) },
				order: "ascending",
				ranges: [{ start: 1n, end: end - 1n }],
			}),
		);
	// Arrival reads, as the Rust test's: an ordered one would wait out the missing group 3.
	const read = async (reader: ReturnType<typeof bounded>, count: number) => {
		const got: bigint[] = [];
		for (let i = 0; i < count; i++) got.push((await reader.recvGroup())?.start ?? -1n);
		return got;
	};
	try {
		const reader = bounded(3n);
		expect(await read(reader, 2)).toEqual([1n, 2n]);
		// The read ends with its window, while the covered subscription stays open.
		expect(await reader.recvGroup()).toBeUndefined();
		expect(producer.subscription.peek()).toBeDefined();

		const again = bounded(3n);
		expect(await read(again, 2)).toEqual([1n, 2n]);

		const wider = bounded(6n);
		expect(await read(wider, 4)).toEqual([1n, 2n, 4n, 5n]);
		reader.close();
		again.close();
		wider.close();
		// The demand goes with the readers.
		while (producer.subscription.peek() !== undefined) await producer.subscription.changed();
	} finally {
		remote.close();
		broadcast.close();
		client.abort();
		server.abort();
	}
});

// A time range goes upstream as is, in the track's timescale: the keys of the groups starting at
// those times, both ends inclusive.
test("integration: lite-07 serves a time range", async () => {
	const pair = createMockTransportPair(Lite.ALPN_07);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const broadcast = publish(origin, Path.from("test"));
	const producer = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	// Keyed by start, as the wire names a group: one per second.
	for (let start = 0n; start < 10_000n; start += 1000n) {
		const group = hooks.createEmpty(producer, start);
		group.writeFrame(textFrame(`${start}`, Timestamp.fromMillis(Number(start))));
		group.finish();
	}

	const remote = wireOf(client).consume(Path.from("test"));
	try {
		const reader = remote.track("video").subscribe(
			withMax({
				delay: { max: null },
				order: "ascending",
				ranges: [{ start: 2000n, end: 5000n }],
			}),
		);
		const got: bigint[] = [];
		for (let i = 0; i < 4; i++) got.push((await reader.recvGroup())?.start ?? -1n);
		expect(got.sort((a, b) => (a < b ? -1 : 1))).toEqual([2000n, 3000n, 4000n, 5000n]);
		reader.close();
	} finally {
		remote.close();
		broadcast.close();
		client.abort();
		server.abort();
	}
});

test("integration: lite draft-06", async () => {
	// Exercises announce ids: every active assigns an ordinal on the wire.
	await runPublishSubscribeFlow(Lite.ALPN_06);
});

// A subscriber learns a track's properties over a TRACK stream before it subscribes. The
// publisher holds the track for that stream until the subscriber closes it, which it does once
// its SUBSCRIBE is answered, so a publisher starting the track on demand sees one request and one
// demand edge per viewer rather than one for each stream with a gap in between.
test.each([Lite.ALPN_05, Lite.ALPN_06, Lite.ALPN_07])(
	"integration: %s demand holds across a subscription's TRACK and SUBSCRIBE",
	async (protocol) => {
		using clock = manual();
		const pair = createMockTransportPair(protocol);
		const origin = new OriginProducer();
		const [client, server] = await Promise.all([
			connect(url, { transport: pair.client }),
			accept(pair.server, url, { publish: origin.consume() }),
		]);

		const broadcast = publish(origin, Path.from("test"));
		// Whether anyone subscribes to the served track, recorded on each change.
		const edges: boolean[] = [];
		let producer: TrackProducer | undefined;
		let dispose = () => {};
		let requests = 0;
		const serving = (async () => {
			for (;;) {
				const request = await wireOf(broadcast).requested();
				if (!request) return;
				requests++;
				producer = request.accept({ timescale: Timescale.MILLI });
				const wanted = producer.demand().wanted;
				const edge = () => {
					const now = wanted.peek();
					if (edges.at(-1) !== now) edges.push(now);
				};
				edge();
				dispose = wanted.subscribe(edge);
				producer.writeFrame(textFrame("hello"));
			}
		})();

		const remote = wireOf(client).consume(Path.from("test"));
		const track = remote.track("video").subscribe().ordered();
		expect(await track.readFrame().then(frameText)).toBe("hello");
		await clock.advance(Duration.millis(50));
		// One request, wanted from its subscription on and never let go in between.
		if (!producer) throw new Error("the track was never answered");
		const served = producer;
		expect(requests).toBe(1);
		expect(edges.filter((edge) => edge)).toEqual([true]);
		expect(edges.at(-1)).toBe(true);

		track.close();
		await withTimeout(unwanted(served.demand()), Duration.millis(1000), "demand outlived the reader");
		expect(edges.at(-1)).toBe(false);
		expect(edges.filter((edge) => edge)).toEqual([true]);

		dispose();
		remote.close();
		broadcast.close();
		await serving;
		client.abort();
		server.abort();
	},
);

test("integration: lite draft-06 announce lifecycle", async () => {
	const pair = createMockTransportPair(Lite.ALPN_06);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	// Announced before the client asks, so it can ride the initial set.
	const first = publish(origin, Path.from("first"));

	const announced = client.wireRoutes();
	let entry = await announced.next();
	if (!entry) throw new Error("expected announce");
	expect(entry.prefix).toBe("first" as Path.Valid);
	expect(entry.kind).toBe("start");

	// A live announce.
	const second = publish(origin, Path.from("second"));
	entry = await announced.next();
	if (!entry) throw new Error("expected announce");
	expect(entry.prefix).toBe("second" as Path.Valid);
	expect(entry.kind).toBe("start");

	// Unannounce: retracted by announce id on the wire.
	second.close();
	entry = await announced.next();
	if (!entry) throw new Error("expected unannounce");
	expect(entry.prefix).toBe("second" as Path.Valid);
	expect(entry.kind).toBe("end");

	// Re-announce the same path: a fresh announce assigning a fresh id.
	const secondAgain = publish(origin, Path.from("second"));
	entry = await announced.next();
	if (!entry) throw new Error("expected re-announce");
	expect(entry.prefix).toBe("second" as Path.Valid);
	expect(entry.kind).toBe("start");

	// Cleanup
	first.close();
	secondAgain.close();
	announced.close();
	client.abort();
	server.abort();
});

/** Collect announced prefixes until `until` arrives. */
async function announcedUntil(announced: Announce.WireRoutes, until: string) {
	const seen: string[] = [];
	while (!seen.includes(until)) {
		const entry = await withTimeout(announced.next(), Duration.millis(1000), `waiting for ${until}`);
		if (!entry) throw new Error("announcements ended");
		seen.push(entry.prefix);
	}
	return seen;
}

// A `.`-named broadcast is left out of discovery unless the request opts in or names the
// dot segment. lite-06 cannot carry the opt-in, so its peer never lists the hidden path.
for (const [protocol, carriesOptIn] of [
	[Lite.ALPN_07, true],
	[Lite.ALPN_06, false],
	[Ietf.ALPN.DRAFT_18, true],
] as const) {
	test(`integration: ${protocol} hides dot paths from discovery`, async () => {
		const pair = createMockTransportPair(protocol);
		const origin = new OriginProducer();
		const [client, server] = await Promise.all([
			connect(url, { transport: pair.client }),
			accept(pair.server, url, { publish: origin.consume() }),
		]);

		// Published first, so a reader that may see it lists it before `visible`.
		const hidden = publish(origin, Path.from(".x/y"));
		const visible = publish(origin, Path.from("visible"));

		const plain = client.wireRoutes();
		expect(await announcedUntil(plain, "visible")).toEqual(["visible"]);

		// An IETF reader shares the session's table, so `visible` may land before the
		// opted-in request's own answer; wait on the hidden path itself where it is due.
		const opted = client.wireRoutes(undefined, { hidden: true });
		if (carriesOptIn) await announcedUntil(opted, ".x/y");
		else expect(await announcedUntil(opted, "visible")).toEqual(["visible"]);

		if (carriesOptIn) {
			const named = client.wireRoutes(Path.from(".x"));
			expect(await announcedUntil(named, ".x/y")).toEqual([".x/y"]);
			named.close();
		}

		plain.close();
		opted.close();
		hidden.close();
		visible.close();
		client.abort();
		server.abort();
	});
}

/** A stream reset as a transport delivers one: the peer's code, and nothing else useful. */
class Reset extends Error {
	readonly source = "stream" as const;
	readonly streamErrorCode: number;

	constructor(code: number) {
		super("");
		this.streamErrorCode = code;
	}
}

test("integration: a group reset carries the peer's code to the subscriber", async () => {
	const pair = createMockTransportPair(Lite.ALPN_06);
	const origin = new OriginProducer();

	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const broadcast = publish(origin, Path.from("test"));
	const producer = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));

	const remote = wireOf(client).consume(Path.from("test"));
	const track = remote.track("video").subscribe().ordered();

	const group = hooks.appendNext(producer);
	group.writeFrame(textFrame("frame"));

	const consumer = await track.nextGroup();
	if (!consumer) throw new Error("expected a group");
	expect(await consumer.readFrame().then(frameText)).toBe("frame");

	// Reset the group stream the way a peer that dropped the group does.
	hooks.abortGroup(group, new Reset(2));

	// The subscriber reads the code back off a typed error rather than whichever shape the
	// transport produced, so nothing has to feature-detect a browser global.
	const err = await consumer.readFrame().then(
		() => undefined,
		(e: unknown) => e,
	);
	expect(err).toBeInstanceOf(StreamError);
	expect((err as StreamError).code).toBe(StreamCode.DeliveryTimeout);

	broadcast.close();
	remote.close();
	client.abort();
	server.abort();
});

test("integration: a locally raised group error reaches the peer as its own code", async () => {
	const pair = createMockTransportPair(Lite.ALPN_06);
	const origin = new OriginProducer();

	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const broadcast = publish(origin, Path.from("test"));
	const producer = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));

	const remote = wireOf(client).consume(Path.from("test"));
	const track = remote.track("video").subscribe().ordered();

	const group = hooks.appendNext(producer);
	group.writeFrame(textFrame("frame"));

	const consumer = await track.nextGroup();
	if (!consumer) throw new Error("expected a group");
	expect(await consumer.readFrame().then(frameText)).toBe("frame");

	// The publisher's own cache dropped the rest of the group. Nothing hand-builds a transport
	// error here, which is the point: the condition is raised the way the library raises it.
	hooks.abortGroup(group, new TooFarBehind());

	const err = await consumer.readFrame().then(
		() => undefined,
		(e: unknown) => e,
	);
	// Without the mapping this arrives as StreamCode.Internal (0), which reads as a crash on the
	// publisher's side rather than a reader that fell behind.
	expect(err).toBeInstanceOf(StreamError);
	expect((err as StreamError).code).toBe(StreamCode.TooFarBehind);
	// And the reverse direction agrees, so a gap is one class whichever side it happened on.
	expect(err).toBeInstanceOf(TooFarBehind);

	broadcast.close();
	remote.close();
	client.abort();
	server.abort();
});

test("integration: subscribing to a broadcast already gone is refused as Unroutable", async () => {
	const pair = createMockTransportPair(Lite.ALPN_06);
	const origin = new OriginProducer();

	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	// Announced, so the subscribe is attempted, but the publisher drops it before the subscribe
	// arrives and answers with a reset instead of a track.
	const broadcast = publish(origin, Path.from("test"));
	const remote = wireOf(client).consume(Path.from("test"));
	broadcast.close();

	const track = remote.track("video").subscribe();
	const err = await withTimeout(Promise.resolve(track.closed), Duration.millis(1000), "track never closed");
	expect(err).toBeInstanceOf(StreamError);
	expect((err as StreamError).code).toBe(StreamCode.Unroutable);

	remote.close();
	client.abort();
	server.abort();
});

test("integration: lite draft-07 fetches a cached group", async () => {
	const enc = new TextEncoder();
	const dec = new TextDecoder();
	const pair = createMockTransportPair(Lite.ALPN_07);
	const origin = new OriginProducer();

	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const broadcast = publish(origin, Path.from("test"));
	const producer = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));

	const group0 = producer.appendGroup({ payload: enc.encode("alpha"), timestamp: Timestamp.fromMillis(10) });
	group0.writeFrame({ payload: enc.encode("beta"), timestamp: Timestamp.fromMillis(15) });
	group0.finish();
	producer.appendGroup({ payload: enc.encode("newer"), timestamp: Timestamp.fromMillis(20) }).finish();

	// Fetch the first group without holding a live subscription; the timestamps round-trip.
	const remote = wireOf(client).consume(Path.from("test"));
	const fetched = await remote.track("video").fetchGroup(10n);

	const first = await fetched.readFrame();
	expect(dec.decode(first?.payload)).toBe("alpha");
	expect(first?.timestamp?.asMillis()).toBe(10);

	const second = await fetched.readFrame();
	expect(dec.decode(second?.payload)).toBe("beta");
	expect(second?.timestamp?.asMillis()).toBe(15);

	expect(await fetched.readFrame()).toBeUndefined();

	broadcast.close();
	remote.close();
	client.abort();
	server.abort();
});

test.each(["gap", "end"])("integration: lite fetch rejects coalesced misses at %s with NotFound", async (missing) => {
	const pair = createMockTransportPair(Lite.ALPN_07);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);
	const broadcast = publish(origin, Path.from("test"));
	let serving: Promise<void> | undefined;
	if (missing === "gap") {
		const producer = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));
		const group = hooks.createEmpty(producer, 1n);
		group.finish();
	} else {
		serving = (async () => {
			for (;;) {
				const request = await wireOf(broadcast).requested();
				if (!request) return;
				const accepted = request.accept({ timescale: Timescale.MILLI });
				accepted.finish();
				accepted.close();
			}
		})();
	}
	const remote = wireOf(client).consume(Path.from("test"));
	try {
		const track = remote.track("video");
		const results = await Promise.allSettled([track.fetchGroup(0n), track.fetchGroup(0n)]);
		for (const result of results) {
			expect(result.status).toBe("rejected");
			if (result.status !== "rejected") throw new Error("missing group was accepted");
			expect(result.reason).toBeInstanceOf(StreamError);
			expect(result.reason.code).toBe(StreamCode.NotFound);
		}
		if (results[0].status === "rejected" && results[1].status === "rejected") {
			expect(results[0].reason).toBe(results[1].reason);
		}
	} finally {
		broadcast.close();
		await serving;
		remote.close();
		client.abort();
		server.abort();
		origin.close();
	}
});

test("integration: lite draft-05 coalesces concurrent fetches of one group", async () => {
	const enc = new TextEncoder();
	const dec = new TextDecoder();
	const pair = createMockTransportPair(Lite.ALPN_05);
	const origin = new OriginProducer();

	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const broadcast = publish(origin, Path.from("test"));
	const producer = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));

	const group0 = hooks.appendNext(producer);
	group0.writeFrame({ payload: enc.encode("alpha"), timestamp: Timestamp.fromMillis(10) });
	group0.writeFrame({ payload: enc.encode("beta"), timestamp: Timestamp.fromMillis(15) });
	group0.finish();

	const remote = wireOf(client).consume(Path.from("test"));
	const trackConsumer = remote.track("video");

	// Two concurrent fetches of the same group coalesce onto one upstream copy; each reads an
	// independent mirror that still sees the full group.
	const [a, b] = await Promise.all([trackConsumer.fetchGroup(0n), trackConsumer.fetchGroup(0n)]);

	for (const fetched of [a, b]) {
		expect(dec.decode((await fetched.readFrame())?.payload)).toBe("alpha");
		expect(dec.decode((await fetched.readFrame())?.payload)).toBe("beta");
		expect(await fetched.readFrame()).toBeUndefined();
	}

	// After the coalesced fetch completes and its cache entry evicts, the same group re-fetches.
	const again = await trackConsumer.fetchGroup(0n);
	expect(dec.decode((await again.readFrame())?.payload)).toBe("alpha");
	expect(dec.decode((await again.readFrame())?.payload)).toBe("beta");
	expect(await again.readFrame()).toBeUndefined();

	broadcast.close();
	remote.close();
	client.abort();
	server.abort();
});

test("integration: lite draft-07 fetches an in-progress group", async () => {
	const enc = new TextEncoder();
	const dec = new TextDecoder();
	const pair = createMockTransportPair(Lite.ALPN_07);
	const origin = new OriginProducer();

	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const broadcast = publish(origin, Path.from("test"));
	const producer = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));

	// Open the group and write one frame, but leave it open (in-progress).
	const group0 = producer.appendGroup({ payload: enc.encode("alpha"), timestamp: Timestamp.fromMillis(10) });

	const remote = wireOf(client).consume(Path.from("test"));
	const fetched = await remote.track("video").fetchGroup(10n);

	const first = await fetched.readFrame();
	expect(dec.decode(first?.payload)).toBe("alpha");

	// Frames appended after the fetch started must still stream through, not be truncated.
	group0.writeFrame({ payload: enc.encode("beta"), timestamp: Timestamp.fromMillis(15) });
	const second = await fetched.readFrame();
	expect(dec.decode(second?.payload)).toBe("beta");
	expect(second?.timestamp?.asMillis()).toBe(15);

	group0.finish();
	expect(await fetched.readFrame()).toBeUndefined();

	broadcast.close();
	remote.close();
	client.abort();
	server.abort();
});

// The publisher caches TRACK_INFO so it only asks the application once per track. The cache
// has to expire with the broadcast that answered it: a republish puts a different producer
// on the path, and its immutable properties are its own.
test("integration: lite draft-07 track info follows a republished broadcast", async () => {
	const pair = createMockTransportPair(Lite.ALPN_07);
	const origin = new OriginProducer();

	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const path = Path.from("test");
	const first = publish(origin, path);
	defined(first.createTrack("video", { priority: 1, timescale: Timescale.MILLI, maxAge: Duration.millis(1000) }));

	const remote = wireOf(client).consume(path);
	const before = await remote.track("video").info();
	expect(before.priority).toBe(1);
	expect(before.timescale).toBe(Timescale.MILLI);
	expect(before.maxAge).toEqual(Duration.millis(1000));

	// Replace the broadcast on the same path with one whose track declares different
	// immutable properties.
	const second = publish(origin, path);
	defined(second.createTrack("video", { priority: 7, timescale: Timescale.MICRO, maxAge: Duration.millis(5000) }));

	const after = await remote.track("video").info();
	expect(after.priority).toBe(7);
	expect(after.timescale).toBe(Timescale.MICRO);
	expect(after.maxAge).toEqual(Duration.millis(5000));

	first.close();
	second.close();
	remote.close();
	client.abort();
	server.abort();
});

// An authored track omitting maxAge advertises the zero default, an explicit null advertises no
// limit, which a consumer decodes as absence, and a number goes out as itself. Before lite-05
// nothing is carried, nor over moq-transport, whose MAX_CACHE_DURATION would expire the newest
// group too. A received track without one has no publisher limit.
test.each([Lite.ALPN_03, Lite.ALPN_05, Lite.ALPN_07, Ietf.ALPN.DRAFT_22])(
	"integration: %s carries the authored max age default, null, and a value",
	async (alpn) => {
		const pair = createMockTransportPair(alpn);
		const origin = new OriginProducer();
		const [client, server] = await Promise.all([
			connect(url, { transport: pair.client }),
			accept(pair.server, url, { publish: origin.consume() }),
		]);

		const path = Path.from("test");
		const broadcast = publish(origin, path);
		const tracks = {
			omitted: defined(broadcast.createTrack("omitted", { timescale: Timescale.MILLI })),
			unlimited: defined(broadcast.createTrack("unlimited", { timescale: Timescale.MILLI, maxAge: null })),
			explicit: defined(
				broadcast.createTrack("explicit", { timescale: Timescale.MILLI, maxAge: Duration.millis(5000) }),
			),
		};
		expect((await tracks.omitted.info()).maxAge).toEqual(Duration.ZERO);
		expect((await tracks.unlimited.info()).maxAge).toBeNull();

		const remote = wireOf(client).consume(path);
		const info = async (name: string) => {
			// moq-transport answers info through a subscription, so hold one open.
			const sub = remote.track(name).subscribe();
			try {
				return await withTimeout(sub.info(), Duration.millis(5_000), `${name} info`);
			} finally {
				sub.close();
			}
		};
		const carried = alpn !== Lite.ALPN_03 && alpn !== Ietf.ALPN.DRAFT_22;
		expect((await info("omitted")).maxAge).toEqual(carried ? Duration.ZERO : null);
		expect((await info("unlimited")).maxAge).toBeNull();
		expect((await info("explicit")).maxAge).toEqual(carried ? Duration.millis(5000) : null);

		broadcast.close();
		remote.close();
		client.abort();
		server.abort();
	},
);

// A fetch reads the same cache to decide the timescale it serves frames in, so a stale entry
// quantizes the successor's timestamps to the predecessor's resolution.
test("integration: lite draft-07 fetch uses the republished track's timescale", async () => {
	const enc = new TextEncoder();
	const pair = createMockTransportPair(Lite.ALPN_07);
	const origin = new OriginProducer();

	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const path = Path.from("test");
	const first = publish(origin, path);
	const firstTrack = defined(first.createTrack("video", { timescale: Timescale.MILLI }));
	firstTrack.appendGroup({ payload: enc.encode("alpha"), timestamp: Timestamp.fromMillis(10) }).finish();

	// Prime the publisher's TRACK_INFO cache against the predecessor.
	const remote = wireOf(client).consume(path);
	expect((await remote.track("video").info()).timescale).toBe(Timescale.MILLI);

	const second = publish(origin, path);
	const secondTrack = defined(second.createTrack("video", { timescale: Timescale.MICRO }));
	secondTrack.appendGroup({ payload: enc.encode("beta"), timestamp: Timestamp.fromMicros(1234) }).finish();

	// A millisecond timescale would round this to 1000us.
	const fetched = await remote.track("video").fetchGroup(1234n);
	const frame = await fetched.readFrame();
	expect(frame?.timestamp?.asMicros()).toBe(1234);

	first.close();
	second.close();
	remote.close();
	client.abort();
	server.abort();
});

// We list no tracks by PUBLISH, so a SUBSCRIBE_TRACKS is refused NOT_SUPPORTED on its own stream, and
// the subscription already on the session keeps going.
test("integration: ietf SUBSCRIBE_TRACKS is refused per request", async () => {
	for (const [protocol, version] of [
		[Ietf.ALPN.DRAFT_18, Ietf.Version.DRAFT_18],
		[Ietf.ALPN.DRAFT_20, Ietf.Version.DRAFT_20],
		[Ietf.ALPN.DRAFT_22, Ietf.Version.DRAFT_22],
	] as const) {
		const pair = createMockTransportPair(protocol);
		const origin = new OriginProducer();

		const [client, server] = await Promise.all([
			connect(url, { transport: pair.client }),
			accept(pair.server, url, { publish: origin.consume() }),
		]);

		const broadcast = publish(origin, Path.from("test"));
		const served: TrackProducer[] = [];
		const serving = (async () => {
			for (;;) {
				const req = await wireOf(broadcast).requested();
				if (!req) break;
				const track = req.accept({ timescale: Timescale.MILLI });
				track.writeFrame(textFrame("before", Timestamp.fromMillis(0)));
				served.push(track);
			}
		})();

		const remote = wireOf(client).consume(Path.from("test"));
		const track = remote.track("video").subscribe().ordered();
		expect(await track.readFrame().then(frameText)).toBe("before");

		const bidi = await pair.client.createBidirectionalStream();
		const listing = new Stream({ ...bidi, version });
		// SUBSCRIBE_TRACKS (0x51): Request ID 62, the prefix "room", and no parameters.
		await listing.writer.u53(0x51);
		await listing.writer.write(Uint8Array.from([0, 8, 62, 1, 4, ...new TextEncoder().encode("room"), 0]));
		expect(await listing.reader.u53()).toBe(RequestError.id);
		expect((await RequestError.decode(listing.reader, version)).errorCode).toBe(0x3);

		for (const producer of served) producer.writeFrame(textFrame("after", Timestamp.fromMillis(1)));
		expect(await track.readFrame().then(frameText)).toBe("after");

		broadcast.close();
		await serving;
		remote.close();
		client.close();
		server.close();
	}
});

test("integration: ietf draft-18", async () => {
	await runPublishSubscribeFlow(Ietf.ALPN.DRAFT_18);
});

// consume(path) dedupes per path: repeat calls for a still-live path share one reference-counted
// broadcast, so it stays live until every handle closes and a closed path re-consumes fresh.
async function runConsumeDedup(protocol: string, versions?: string[]) {
	const pair = createMockTransportPair(protocol);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { versions, publish: origin.consume() }),
	]);

	// Two handles to the same path share one broadcast: closing the first leaves it live...
	const first = wireOf(client).consume(Path.from("shared"));
	const second = wireOf(client).consume(Path.from("shared"));
	first.close();
	expect(first.closed.peek()).toBeUndefined();
	expect(second.closed.peek()).toBeUndefined();

	// ...and closing the last handle closes the shared broadcast (both handles observe it).
	second.close();
	expect(first.closed.peek()).toBeDefined();
	expect(second.closed.peek()).toBeDefined();

	// A different path is independent: a lone handle closes the broadcast immediately.
	const other = wireOf(client).consume(Path.from("other"));
	other.close();
	expect(other.closed.peek()).toBeDefined();

	// Once closed, the path re-consumes fresh (a new live handle).
	const third = wireOf(client).consume(Path.from("shared"));
	expect(third.closed.peek()).toBeUndefined();
	third.close();

	client.abort();
	server.abort();
}

// Closing the last subscriber to a track tears the wire subscription down, so the publisher stops
// serving it instead of sending groups to a reader that left.
async function runSubscriberTeardown(protocol: string, versions?: string[]) {
	const pair = createMockTransportPair(protocol);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { versions, publish: origin.consume() }),
	]);

	const broadcast = publish(origin, Path.from("test"));
	const video = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	video.writeFrame(textFrame("hello"));

	const remote = wireOf(client).consume(Path.from("test"));
	const sub = remote.track("video").subscribe().ordered();
	expect(await sub.readFrame().then(frameText)).toBe("hello");

	// The publisher now has a live downstream reader for the track.
	await waitFor(video.demand().wanted, (wanted) => wanted);

	// Closing the only subscriber must tear the wire subscription down, so demand drops on the
	// publisher rather than the relay serving groups to nobody.
	sub.close();
	await waitFor(video.demand().wanted, (wanted) => !wanted);

	broadcast.close();
	remote.close();
	client.abort();
	server.abort();
}

test("integration: lite subscriber teardown on last unsubscribe", async () => {
	await runSubscriberTeardown(Lite.ALPN_06);
});

test("integration: ietf subscriber teardown on last unsubscribe", async () => {
	await runSubscriberTeardown(Ietf.ALPN.DRAFT_18);
});

// A fetched group can stay open indefinitely (a catalog track, a JSON stream), so abandoning the
// fetch must cancel its upstream rather than wait for a stream end that never comes.
test("integration: lite fetch teardown when the reader abandons an open group", async () => {
	const pair = createMockTransportPair(Lite.ALPN_06);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const broadcast = publish(origin, Path.from("test"));
	const video = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	const group = hooks.appendNext(video); // deliberately left open: an indefinite group.
	group.writeFrame(textFrame("hello"));

	const remote = wireOf(client).consume(Path.from("test"));
	const fetched = await remote.track("video").fetchGroup(group.start);
	expect(await fetched.readFrame().then(frameText)).toBe("hello");

	// The publisher is now serving the still-open group.
	await waitFor(group.demand().wanted, (wanted) => wanted);

	// Abandoning the fetch cancels its upstream, so the publisher stops serving instead of
	// pumping an open group to a reader that left.
	fetched.close();
	await waitFor(group.demand().wanted, (wanted) => !wanted);

	group.finish();
	broadcast.close();
	remote.close();
	client.abort();
	server.abort();
});

// Older drafts have no TRACK stream or SUBSCRIBE_UPDATE, so the demand loop must still tear the
// subscription down through the plain stream-close path.
test("integration: lite draft-01 subscriber teardown on last unsubscribe", async () => {
	await runSubscriberTeardown("", ["moq-lite-01"]);
});

// Two subscribers to one track dedupe onto a single wire subscription: closing one keeps it alive
// for the other, and only the last close tears it down.
test("integration: lite fan-out keeps the upstream until the last subscriber leaves", async () => {
	const pair = createMockTransportPair(Lite.ALPN_06);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const broadcast = publish(origin, Path.from("test"));
	const video = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	video.writeFrame(textFrame("hello", Timestamp.fromMillis(0)));

	const remote = wireOf(client).consume(Path.from("test"));
	const a = remote.track("video").subscribe().ordered();
	const b = remote.track("video").subscribe().ordered();
	expect(await a.readFrame().then(frameText)).toBe("hello");
	expect(await b.readFrame().then(frameText)).toBe("hello");
	await waitFor(video.demand().wanted, (wanted) => wanted);

	// Closing one leaves the shared upstream serving the other.
	a.close();
	video.writeFrame(textFrame("more", Timestamp.fromMillis(1)));
	expect(await b.readFrame().then(frameText)).toBe("more");
	expect(video.demand().wanted.peek()).toBe(true);

	// The last close tears it down.
	b.close();
	await waitFor(video.demand().wanted, (wanted) => !wanted);

	broadcast.close();
	remote.close();
	client.abort();
	server.abort();
});

// Repeated subscribe/unsubscribe cycles must each tear down and re-open cleanly (the 40-toggle
// scenario in the issue), never wedging the shared cache or leaking a subscription.
test("integration: lite re-subscribe re-opens the upstream after each teardown", async () => {
	const pair = createMockTransportPair(Lite.ALPN_06);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const broadcast = publish(origin, Path.from("test"));
	const video = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));

	const remote = wireOf(client).consume(Path.from("test"));

	for (let i = 0; i < 8; i++) {
		video.writeFrame(textFrame(`hello-${i}`, Timestamp.fromMillis(i)));
		const sub = remote.track("video").subscribe().ordered();
		expect(await sub.readFrame().then(frameText)).toBe(`hello-${i}`);
		await waitFor(video.demand().wanted, (wanted) => wanted);

		sub.close();
		await waitFor(video.demand().wanted, (wanted) => !wanted);
	}

	broadcast.close();
	remote.close();
	client.abort();
	server.abort();
});

// Coalesced fetches of one open group share a single upstream: closing one keeps it flowing
// for the other, and only the last abandon cancels it.
test("integration: lite coalesced fetch stays until every reader abandons the open group", async () => {
	const pair = createMockTransportPair(Lite.ALPN_06);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const broadcast = publish(origin, Path.from("test"));
	const video = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	const group = hooks.appendNext(video); // open
	group.writeFrame(textFrame("hello"));

	const remote = wireOf(client).consume(Path.from("test"));
	const f1 = await remote.track("video").fetchGroup(group.start);
	const f2 = await remote.track("video").fetchGroup(group.start);
	expect(await f1.readFrame().then(frameText)).toBe("hello");
	expect(await f2.readFrame().then(frameText)).toBe("hello");
	await waitFor(group.demand().wanted, (wanted) => wanted);

	// Closing one coalesced reader keeps the shared upstream flowing for the other.
	f1.close();
	group.writeFrame(textFrame("more"));
	expect(await f2.readFrame().then(frameText)).toBe("more");
	expect(group.demand().wanted.peek()).toBe(true);

	// The last abandon cancels the upstream.
	f2.close();
	await waitFor(group.demand().wanted, (wanted) => !wanted);

	group.finish();
	broadcast.close();
	remote.close();
	client.abort();
	server.abort();
});

// A fetch that coalesces after the last reader left, but before its SUBSCRIBE is cancelled,
// re-arms the demand watch. The frame read in flight across that re-arm must still reach the group.
// The window is a few microtasks wide, so the late reader arrives after every delay across it.
test("integration: lite fetch re-armed by a late reader keeps every frame", async () => {
	using clock = manual();
	const pair = createMockTransportPair(Lite.ALPN_07);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const broadcast = publish(origin, Path.from("test"));
	const video = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	const remote = wireOf(client).consume(Path.from("test"));

	for (let delay = 0; delay <= 12; delay++) {
		const group = hooks.appendNext(video); // open
		// Lite-07 keys a group by its start time.
		const at = Timestamp.fromMillis(Number(group.start));
		group.writeFrame(textFrame("hello", at));

		const f1 = await remote.track("video").fetchGroup(group.start);
		expect(await f1.readFrame().then(frameText)).toBe("hello");

		f1.close();
		for (let i = 0; i < delay; i++) await Promise.resolve();
		const f2 = await remote.track("video").fetchGroup(group.start);
		expect(await f2.readFrame().then(frameText)).toBe("hello");

		group.writeFrame(textFrame("more", at));
		const more = f2.readFrame().then(frameText);
		expect(`${delay}: ${await settlesWithin(more, clock, Duration.millis(500))}`).toBe(`${delay}: true`);
		expect(await more).toBe("more");

		f2.close();
		group.finish();
	}

	broadcast.close();
	remote.close();
	client.abort();
	server.abort();
});

// A finite group must still deliver every frame and end cleanly (the demand watch must not disturb
// normal completion), exercising the per-frame loop many times.
test("integration: lite fetch delivers every frame of a finite multi-frame group", async () => {
	const pair = createMockTransportPair(Lite.ALPN_06);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const broadcast = publish(origin, Path.from("test"));
	const video = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	const group = hooks.appendNext(video);
	const count = 50;
	for (let i = 0; i < count; i++) group.writeFrame(textFrame(`f${i}`));
	group.finish(); // finite

	const remote = wireOf(client).consume(Path.from("test"));
	const fetched = await remote.track("video").fetchGroup(group.start);
	for (let i = 0; i < count; i++) {
		expect(await fetched.readFrame().then(frameText)).toBe(`f${i}`);
	}
	// Every frame read, then a clean end.
	expect(await fetched.readFrame().then(frameText)).toBeUndefined();

	broadcast.close();
	remote.close();
	client.abort();
	server.abort();
});

test("integration: lite consume dedup", async () => {
	await runConsumeDedup(Lite.ALPN_05);
});

test("integration: ietf consume dedup", async () => {
	await runConsumeDedup(Ietf.ALPN.DRAFT_18);
});

test("integration: subscribe to non-existent broadcast", async () => {
	const pair = createMockTransportPair(Ietf.ALPN.DRAFT_18);
	const origin = new OriginProducer();

	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	// Client tries to consume a broadcast that nobody is publishing
	const remote = wireOf(client).consume(Path.from("nonexistent"));
	const track = remote.track("video").subscribe().ordered();

	// Reading should eventually error since the broadcast doesn't exist
	await expect(
		(async () => {
			await track.readFrame().then(frameText);
		})(),
	).rejects.toThrow();

	client.abort();
	server.abort();
});

// Resolves once `signal` satisfies `pred`, returning the matching value.
test("integration: a follower waits for a late publisher", async () => {
	using clock = manual();
	const pair = createMockTransportPair(Lite.ALPN_06);
	const origin = new OriginProducer();
	const clientOrigin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client, consume: clientOrigin }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	// Serves every requested track with `payload`, until the broadcast closes.
	const serve = async (broadcast: BroadcastProducer, payload: string) => {
		for (;;) {
			const req = await wireOf(broadcast).requested();
			if (!req) break;
			req.accept({ timescale: Timescale.MILLI }).writeFrame(textFrame(payload));
		}
	};

	// Nobody publishes this path yet. A blind consume would be reset (see the
	// "subscribe to non-existent broadcast" test); the handle just stays offline.
	const watched = clientOrigin.follow(Path.from("late"));
	await clock.advance(Duration.millis(50));
	expect(watched.active.peek()).toBeUndefined();

	// The publisher arrives afterwards.
	const first = publish(origin, Path.from("late"));
	const servingFirst = serve(first, "hello");

	const active = await waitFor(watched.active, (b) => b !== undefined);
	if (!active) throw new Error("expected an active broadcast");
	expect(await active.track("video").subscribe().ordered().readFrame().then(frameText)).toBe("hello");

	// It goes away; the request stays open for the next publisher identity.
	first.close();
	await servingFirst;
	await waitFor(watched.active, (b) => b === undefined);
	expect(watched.closed.peek()).toBeUndefined();

	// It comes back under the same name with a fresh consumer on the same request.
	const second = publish(origin, Path.from("late"));
	const servingSecond = serve(second, "world");

	const again = watched;
	const republished = await waitFor(again.active, (b) => b !== undefined);
	if (!republished) throw new Error("expected a republished broadcast");
	expect(republished).not.toBe(active);
	expect(await republished.track("video").subscribe().ordered().readFrame().then(frameText)).toBe("world");

	// Closing the handle releases the broadcast it held.
	again.close();
	expect(again.active.peek()).toBeUndefined();

	second.close();
	await servingSecond;
	client.abort();
	server.abort();
	clientOrigin.close();
});

test("integration: only a request consumes blind without discovery", async () => {
	withoutDiscovery();
	const pair = createMockTransportPair(Lite.ALPN_06);
	const origin = new OriginProducer();
	const clientOrigin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client, consume: clientOrigin }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const broadcast = publish(origin, Path.from("test"));
	const serving = (async () => {
		for (;;) {
			const req = await wireOf(broadcast).requested();
			if (!req) break;
			req.accept({ timescale: Timescale.MILLI }).writeFrame(textFrame("blind"));
		}
	})();

	const followed = clientOrigin.follow(Path.from("test"));
	await until(() => clientOrigin.discovery.peek() === false);
	expect(followed.active.peek()).toBeUndefined();
	const watched = clientOrigin.request(Path.from("test"));
	const active = await waitFor(watched.active, (b) => b !== undefined);
	if (!active) throw new Error("expected an active broadcast");
	expect(await active.track("video").subscribe().ordered().readFrame().then(frameText)).toBe("blind");

	watched.close();
	followed.close();
	broadcast.close();
	await serving;
	client.abort();
	server.abort();
	clientOrigin.close();
});

test("integration: a republish is not served from the previous generation's cache", async () => {
	const pair = createMockTransportPair(Lite.ALPN_06);
	const origin = new OriginProducer();
	const clientOrigin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client, consume: clientOrigin }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const serve = async (broadcast: BroadcastProducer, payload: string) => {
		for (;;) {
			const req = await wireOf(broadcast).requested();
			if (!req) break;
			req.accept({ timescale: Timescale.MILLI }).writeFrame(textFrame(payload));
		}
	};

	const first = publish(origin, Path.from("shared"));
	const servingFirst = serve(first, "old");

	const watched = clientOrigin.follow(Path.from("shared"));
	const active = await waitFor(watched.active, (b) => b !== undefined);
	if (!active) throw new Error("expected an active broadcast");
	expect(await active.track("video").subscribe().ordered().readFrame().then(frameText)).toBe("old");

	// A second holder of the same path, which is what makes the cache reachable: consumed
	// broadcasts are reference-counted, so the handle closing its own copy below does not
	// release the shared one.
	const bystander = wireOf(client).consume(Path.from("shared"));

	first.close();
	await servingFirst;
	await waitFor(watched.active, (b) => b === undefined);
	watched.close();

	// The republish must subscribe fresh. Cloning the cached entry would resolve the previous
	// generation's tracks, which the wire has already reset.
	const second = publish(origin, Path.from("shared"));
	const servingSecond = serve(second, "new");

	const again = clientOrigin.follow(Path.from("shared"));
	const republished = await waitFor(again.active, (b) => b !== undefined);
	if (!republished) throw new Error("expected a republished broadcast");
	expect(await republished.track("video").subscribe().ordered().readFrame().then(frameText)).toBe("new");

	bystander.close();
	again.close();
	second.close();
	await servingSecond;
	client.abort();
	server.abort();
	clientOrigin.close();
});

// Republishing a path on one session makes a new producer under the old name, and the gap between
// them can be a single microtask, so the announce loop keys the path on which producer holds it.
async function runRepublishCycle(protocol: string) {
	const pair = createMockTransportPair(protocol);
	const origin = new OriginProducer();
	const clientOrigin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client, consume: clientOrigin }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const serve = async (broadcast: BroadcastProducer, payload: string) => {
		for (;;) {
			const req = await wireOf(broadcast).requested();
			if (!req) break;
			req.accept({ timescale: Timescale.MILLI }).writeFrame(textFrame(payload));
		}
	};

	const watched = clientOrigin.follow(Path.from("toggle"));
	let previous: BroadcastConsumer | undefined;
	for (let generation = 0; generation < 3; generation++) {
		const payload = `gen${generation}`;
		const producer = publish(origin, Path.from("toggle"));
		const serving = serve(producer, payload);

		// A dead consumer left in place would still satisfy `!== undefined`, so wait for the swap.
		const active = await withTimeout(
			waitFor(watched.active, (b) => b !== undefined && b !== previous),
			Duration.millis(1000),
			`generation ${generation} never came online`,
		);
		if (!active) throw new Error("expected an active broadcast");
		const frame = withTimeout(
			active.track("audio").subscribe().ordered().readFrame().then(frameText),
			Duration.millis(1000),
			`generation ${generation} never served a frame`,
		);
		expect(await frame).toBe(payload);
		previous = active;

		// Unpublish, as the element does when it runs out of media, and go straight back around
		// once the viewer has heard it: the request waits for the next publisher.
		producer.close();
		await serving;
		await withTimeout(
			waitFor(watched.active, (b) => b === undefined),
			Duration.millis(1000),
			`generation ${generation} never ended`,
		);
		expect(watched.closed.peek()).toBeUndefined();
	}

	watched.close();
	origin.close();
	clientOrigin.close();
	client.abort();
	server.abort();
}

test("integration: lite republish on one session swaps the handle every generation", async () => {
	await runRepublishCycle(Lite.ALPN_06);
});

// moq-transport withdraws by reset, which the replacement request does not wait behind.
test.each([Ietf.ALPN.DRAFT_18, Ietf.ALPN.DRAFT_22])(
	"integration: %s republish withdrawn by reset swaps the handle",
	async (protocol) => {
		await runRepublishCycle(protocol);
	},
);

test("integration: a blind handle picks up a publisher that arrives late", async () => {
	withoutDiscovery();
	const pair = createMockTransportPair(Lite.ALPN_06);
	const origin = new OriginProducer();
	const clientOrigin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client, consume: clientOrigin }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	// Without discovery there is no announcement to wait for, so the handle consumes blind.
	const watched = clientOrigin.request(Path.from("later"));
	const blind = await waitFor(watched.active, (b) => b !== undefined);
	if (!blind) throw new Error("expected a blind consumer");

	// Nobody publishes the path yet, so a subscribe is how the caller finds out. That kills the
	// track, not the handle: a consumed broadcast is scoped to the path, not to one publisher.
	await expect(blind.track("video").subscribe().ordered().readFrame().then(frameText)).rejects.toMatchObject({
		code: StreamCode.Unroutable,
	});
	expect(watched.active.peek()).toBe(blind);

	// So a subscribe made after the publisher finally shows up still works, on the same handle.
	const producer = publish(origin, Path.from("later"));
	const serving = (async () => {
		for (;;) {
			const req = await wireOf(producer).requested();
			if (!req) break;
			req.accept({ timescale: Timescale.MILLI }).writeFrame(textFrame("late"));
		}
	})();

	expect(await blind.track("video").subscribe().ordered().readFrame().then(frameText)).toBe("late");

	watched.close();
	producer.close();
	await serving;
	client.abort();
	server.abort();
	clientOrigin.close();
});

test("integration: a blind handle goes offline when the session dies", async () => {
	withoutDiscovery();
	const pair = createMockTransportPair(Lite.ALPN_06);
	const origin = new OriginProducer();
	const clientOrigin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client, consume: clientOrigin }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const watched = clientOrigin.request(Path.from("whatever"));
	await waitFor(watched.active, (b) => b !== undefined);

	// The gated path goes offline when the announcement stream ends with the session. There is
	// no stream here, so the session itself is what has to clear it.
	server.abort();
	client.abort();
	await waitFor(watched.active, (b) => b === undefined);

	watched.close();
	clientOrigin.close();
});

// The handle and the consume-cache eviction are protocol-agnostic, but their implementations
// are not: each subscriber resolves announcements its own way. These mirror the lite cases.
test("integration: ietf blind handle picks up a publisher that arrives late", async () => {
	withoutDiscovery();
	const pair = createMockTransportPair(Ietf.ALPN.DRAFT_18);
	const origin = new OriginProducer();
	const clientOrigin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client, consume: clientOrigin }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const watched = clientOrigin.request(Path.from("later"));
	const blind = await waitFor(watched.active, (b) => b !== undefined);
	if (!blind) throw new Error("expected a blind consumer");

	// Rejects with 404 rather than resetting the whole handle.
	await expect(blind.track("video").subscribe().ordered().readFrame().then(frameText)).rejects.toThrow(
		"does_not_exist",
	);
	expect(watched.active.peek()).toBe(blind);

	const producer = publish(origin, Path.from("later"));
	const serving = (async () => {
		for (;;) {
			const req = await wireOf(producer).requested();
			if (!req) break;
			req.accept({ timescale: Timescale.MILLI }).writeFrame(textFrame("ietf-late"));
		}
	})();

	expect(await blind.track("video").subscribe().ordered().readFrame().then(frameText)).toBe("ietf-late");

	watched.close();
	producer.close();
	await serving;
	client.abort();
	server.abort();
	clientOrigin.close();
});

// ---------------------------------------------------------------------------
// Origin-fed sessions: the `consume` option end to end.
// ---------------------------------------------------------------------------

/** Poll until `pred` holds, so a regression fails the test instead of hanging it. */
// Yields rather than sleeps, so it also polls under a Manual clock, where only the suite timeout bounds it.
async function until(pred: () => boolean): Promise<void> {
	const deadline = now().saturatingAdd(Duration.millis(1000));
	while (!pred()) {
		if (now().gt(deadline)) throw new Error("timed out waiting for condition");
		await yieldNow();
	}
}

async function runOriginFlow(protocol: string, versions?: string[]) {
	const pair = createMockTransportPair(protocol);
	const serverOrigin = new OriginProducer();
	const clientOrigin = new OriginProducer();

	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client, consume: clientOrigin }),
		accept(pair.server, url, { versions, publish: serverOrigin.consume() }),
	]);

	// The server publishes into its origin; the wire announces it.
	const broadcast = publish(serverOrigin, Path.from("test"));
	const serving = (async () => {
		for (;;) {
			const req = await wireOf(broadcast).requested();
			if (!req) break;
			if (req.name !== "video") {
				req.reject(new Error(`unexpected track: ${req.name}`));
				continue;
			}
			req.accept({ timescale: Timescale.MILLI }).writeFrame(textFrame("hello"));
		}
	})();

	// The announcement lands in the client's origin.
	const reader = clientOrigin.consume();
	const announced = reader.wireRoutes();
	expect(await announced.next()).toMatchObject({ prefix: Path.from("test"), kind: "start" });

	// Consuming through the origin reaches the wire.
	const remote = await routed(reader, Path.from("test"));
	const track = remote.track("video").subscribe().ordered();
	expect(await track.readFrame().then(frameText)).toBe("hello");

	// Unpublishing retracts the entry over the wire and out of the origin.
	broadcast.close();
	expect(await announced.next()).toMatchObject({ prefix: Path.from("test"), kind: "end" });
	await until(() => !wireOf(reader).routes(Path.from("test")));

	await serving;
	track.close();
	remote.close();
	announced.close();
	client.abort();
	server.abort();
	serverOrigin.close();
	clientOrigin.close();
}

test("origin: discovers, consumes, and retracts over lite", async () => {
	await runOriginFlow(Lite.ALPN_05);
});

test("origin: remote entries retract when the session dies, local ones survive", async () => {
	const pair = createMockTransportPair(Lite.ALPN_05);
	const serverOrigin = new OriginProducer();
	const clientOrigin = new OriginProducer();

	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client, consume: clientOrigin }),
		accept(pair.server, url, { publish: serverOrigin.consume() }),
	]);

	publish(serverOrigin, Path.from("remote"));
	const mine = publish(clientOrigin, Path.from("mine"));

	const reader = clientOrigin.consume();
	// Watching is what has the session discover the peer's routes.
	const watching = reader.wireRoutes();
	await until(() => wireOf(reader).routes(Path.from("remote")));

	client.abort();
	server.abort();

	// The session that fed the entry is gone, so the entry goes with it.
	await until(() => !wireOf(reader).routes(Path.from("remote")));

	// The local publish is not the session's to take.
	const local = await routed(reader, Path.from("mine"));
	local.close();

	watching.close();
	mine.close();
	serverOrigin.close();
	clientOrigin.close();
});

test("origin: one origin on both directions consumes locally and never echoes", async () => {
	using clock = manual();
	const pair = createMockTransportPair(Lite.ALPN_05);

	// The client routes both directions through one origin, the FFI default shape.
	const shared = new OriginProducer();
	// The server feeds what the client announces into its own origin, so an echo would land here.
	const serverSees = new OriginProducer();

	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client, publish: shared.consume(), consume: shared }),
		accept(pair.server, url, { publish: serverSees.consume(), consume: serverSees }),
	]);

	// Both sides watch everything, so each session asks the other for announcements.
	const watchingShared = shared.wireRoutes();
	const watchingServer = serverSees.wireRoutes();

	// The server announces a broadcast; it lands in the shared origin as a remote entry.
	{
		const remote = publish(serverSees, Path.from("from-server"));
		const reader = shared.consume();
		await until(() => wireOf(reader).routes(Path.from("from-server")));
		remote.close();
	}

	// The client publishes; consuming its own path through the shared origin is local, no wire.
	const mine = publish(shared, Path.from("from-client"));
	defined(mine.createTrack("chat", { timescale: Timescale.MILLI }));
	const reader = shared.consume();
	const loopback = await routed(reader, Path.from("from-client"));
	const track = loopback.track("chat").subscribe();
	expect(track).toBeDefined();
	track.close();
	loopback.close();

	// The server sees the client's broadcast once, as its own remote entry.
	const serverReader = serverSees.consume();
	await until(() => wireOf(serverReader).routes(Path.from("from-client")));

	// The critical part: the client must NOT re-announce "from-server" back. If it did, the
	// server's forwarder would insert it as a remote entry in serverSees. Give the wire a
	// moment, then check the only remote entry the server has is the client's own broadcast.
	await clock.advance(Duration.millis(50));
	expect(wireOf(serverReader).routes(Path.from("from-server"))).toBe(false);

	watchingShared.close();
	watchingServer.close();
	mine.close();
	client.abort();
	server.abort();
	shared.close();
	serverSees.close();
});

test("origin: a request discovers the peer cannot announce before resolving blind", async () => {
	const refused = withoutDiscovery();
	const pair = createMockTransportPair(Lite.ALPN_05);
	const serverOrigin = new OriginProducer();
	const clientOrigin = new OriginProducer();

	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client, consume: clientOrigin }),
		accept(pair.server, url, { publish: serverOrigin.consume() }),
	]);

	const broadcast = publish(serverOrigin, Path.from("blind"));
	const serving = (async () => {
		for (;;) {
			const req = await wireOf(broadcast).requested();
			if (!req) break;
			req.accept({ timescale: Timescale.MILLI }).writeFrame(textFrame("found you"));
		}
	})();

	const reader = clientOrigin.consume();
	// A request owns discovery, so it learns that this peer needs a blind request.
	expect(wireOf(reader).routes(Path.from("blind"))).toBe(false);

	const request = reader.request(Path.from("blind"));
	await until(() => request.active.peek() !== undefined);

	const front = request.active.peek();
	const track = front?.track("chat").subscribe().ordered();
	if (!track) throw new Error("expected a track");
	expect(await track.readFrame().then(frameText)).toBe("found you");
	expect(refused()).toBe(1);
	expect(reader.discovery.peek()).toBe(false);

	track.close();
	request.close();
	broadcast.close();
	await serving;
	client.abort();
	server.abort();
	serverOrigin.close();
	clientOrigin.close();
});

test.each([Lite.ALPN_03, Lite.ALPN_05, Lite.ALPN_06, Lite.ALPN_07])(
	"%s: closing an announce consumer ends the peer's announce stream",
	async (alpn) => {
		// Counts each stream the peer gave back, and wakes the test on each.
		let ended = 0;
		let changed = Promise.withResolvers<void>();
		const end = (count: number) => {
			ended += count;
			changed.resolve();
			changed = Promise.withResolvers<void>();
		};
		// Wrap the peer's handler so the test sees when its side of the stream ends.
		const run = LitePublisher.prototype.runAnnounce;
		spyOn(LitePublisher.prototype, "runAnnounce").mockImplementation(function (this: LitePublisher, msg, stream) {
			return run.call(this, msg, stream).finally(() => end(1));
		});
		// Lite-07 has one Announce Stream, and gives a prefix back with the edit removing it. The
		// edit counts once its ANNOUNCE_OK is in: until then this side still shows the prefix's
		// claims and holds back its next edit, so a reader opened sooner joins the stale claims and
		// leaves without the peer ever hearing of it.
		const request = LitePublisher.prototype.request;
		const removing: number[] = [];
		let pending = 0;
		spyOn(LitePublisher.prototype, "request").mockImplementation(function (this: LitePublisher, more, remove, add) {
			pending += remove.length;
			if (!more) {
				removing.push(pending);
				pending = 0;
			}
			request.call(this, more, remove, add);
		});
		const receive = Routed.prototype.receive;
		spyOn(Routed.prototype, "receive").mockImplementation(function (this: Routed, msg) {
			const done = receive.call(this, msg);
			if (msg.status === "ok") end(removing.shift() ?? 0);
			return done;
		});
		const pair = createMockTransportPair(alpn);
		const serverOrigin = new OriginProducer();
		const [client, server] = await Promise.all([
			connect(url, { transport: pair.client }),
			accept(pair.server, url, { publish: serverOrigin.consume() }),
		]);
		const broadcast = publish(serverOrigin, Path.from("room/cam"));

		// Repeated watch cycles must each give their stream back, not pile up on the peer.
		for (let i = 1; i <= 3; i++) {
			const announced = client.wireRoutes(Path.from("room"));
			expect((await announced.next())?.kind).toBe("start");
			announced.close();
			while (ended < i) await changed.promise;
			expect(ended).toBe(i);
		}

		broadcast.close();
		client.abort();
		server.abort();
		serverOrigin.close();
	},
);

// Lite-07 sends one edit at a time: a consumer that leaves before the peer answered the edit
// adding its prefix has it removed by the next edit, once that answer is in.
test("moq-lite-07: closing an announce consumer before ANNOUNCE_OK removes its prefix once answered", async () => {
	const request = LitePublisher.prototype.request;
	const edits: { remove: bigint[]; add: string[] }[] = [];
	const answer = Promise.withResolvers<void>();
	spyOn(LitePublisher.prototype, "request").mockImplementation(function (this: LitePublisher, more, remove, add) {
		edits.push({ remove, add: add.map(({ prefix }) => prefix) });
		// The first edit reaches the publisher only once the test lets it.
		if (edits.length === 1) void answer.promise.then(() => request.call(this, more, remove, add));
		else request.call(this, more, remove, add);
	});
	const pair = createMockTransportPair(Lite.ALPN_07);
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: new OriginProducer().consume() }),
	]);

	const announced = client.wireRoutes(Path.from("room"));
	await until(() => edits.length === 1);
	announced.close();
	for (let i = 0; i < 20; i++) await yieldNow();
	// Nothing more is sent while the first edit is unanswered.
	expect(edits).toEqual([{ remove: [], add: ["room"] }]);
	answer.resolve();
	await until(() => edits.length === 2);
	expect(edits[1]).toEqual({ remove: [0n], add: [] });

	client.abort();
	server.abort();
});

test.each([Lite.ALPN_05, Lite.ALPN_06])(
	"%s: closing an announce consumer before ANNOUNCE_OK ends the peer's stream",
	async (alpn) => {
		// The peer never answers, and returns only once the request stream closes.
		let started = 0;
		let ended = 0;
		spyOn(LitePublisher.prototype, "runAnnounce").mockImplementation(async (_msg, stream) => {
			started++;
			await stream.reader.closed.catch(() => {});
			ended++;
		});
		const pair = createMockTransportPair(alpn);
		const [client, server] = await Promise.all([
			connect(url, { transport: pair.client }),
			accept(pair.server, url, { publish: new OriginProducer().consume() }),
		]);

		const announced = client.wireRoutes(Path.from("room"));
		await until(() => started === 1);
		announced.close();
		await until(() => ended === 1);

		client.abort();
		server.abort();
	},
);

for (const alpn of [Lite.ALPN_06, Lite.ALPN_07]) {
	for (const method of ["request", "follow"] as const) {
		test(`${alpn}: a ${method} outlives the listing it resolved through`, async () => {
			using clock = manual();
			const run = LitePublisher.prototype.runAnnounce;
			let started = 0;
			let ended = 0;
			spyOn(LitePublisher.prototype, "runAnnounce").mockImplementation(function (
				this: LitePublisher,
				msg,
				stream,
			) {
				started++;
				return run.call(this, msg, stream).finally(() => ended++);
			});
			// Lite-07 asks and gives back each prefix with an edit on its one Announce Stream.
			const edit = LitePublisher.prototype.request;
			spyOn(LitePublisher.prototype, "request").mockImplementation(function (
				this: LitePublisher,
				more,
				remove,
				add,
			) {
				started += add.length;
				ended += remove.length;
				edit.call(this, more, remove, add);
			});
			const pair = createMockTransportPair(alpn);
			const serverOrigin = new OriginProducer();
			const clientOrigin = new OriginProducer();
			const [client, server] = await Promise.all([
				connect(url, { transport: pair.client, consume: clientOrigin }),
				accept(pair.server, url, { publish: serverOrigin.consume() }),
			]);

			const broadcast = publish(serverOrigin, Path.from("room/cam"));
			const serving = (async () => {
				for (;;) {
					const req = await wireOf(broadcast).requested();
					if (!req) break;
					req.accept({ timescale: Timescale.MILLI }).writeFrame(textFrame(req.name));
				}
			})();

			// Browse, then play what the listing found.
			const reader = clientOrigin.consume();
			const listing = reader.wireRoutes(Path.from("room"));
			expect((await listing.next())?.kind).toBe("start");
			const request = reader[method](Path.from("room/cam"));
			await until(() => request.active.peek() !== undefined);
			const front = request.active.peek();

			// The listing leaves. Its announce request stays open for the request beneath it rather
			// than handing the route to a narrower one, so the identity never changes.
			listing.close();
			await clock.advance(Duration.millis(2000));
			expect([started, ended]).toEqual([1, 0]);
			expect(request.closed.peek()).toBeUndefined();
			expect(request.active.peek()).toBe(front);
			const track = front?.track("after").subscribe().ordered();
			expect(await track?.readFrame().then(frameText)).toBe("after");
			track?.close();

			// Once the request goes too, the announce request lingers out.
			request.close();
			await clock.advance(Duration.millis(2000));
			expect(ended).toBe(1);

			broadcast.close();
			await serving;
			client.abort();
			server.abort();
			serverOrigin.close();
			clientOrigin.close();
		});
	}
}

// As Rust's lazy discovery tests: a request owns its discovery, so nothing watches first.
test.each([Lite.ALPN_05, Lite.ALPN_06, Lite.ALPN_07])(
	"%s: a request on an unwatched path resolves it, or fails Unroutable once the peer syncs",
	async (alpn) => {
		const pair = createMockTransportPair(alpn);
		const serverOrigin = new OriginProducer();
		const clientOrigin = new OriginProducer();
		const [client, server] = await Promise.all([
			connect(url, { transport: pair.client, consume: clientOrigin }),
			accept(pair.server, url, { publish: serverOrigin.consume() }),
		]);
		const broadcast = publish(serverOrigin, Path.from("room/cam"));

		const reader = clientOrigin.consume();
		const found = reader.request(Path.from("room/cam"));
		const missing = reader.request(Path.from("room/missing"));
		await until(() => found.active.peek() !== undefined && missing.closed.peek() !== undefined);
		expect(found.closed.peek()).toBeUndefined();
		const err = missing.closed.peek();
		expect(err).toBeInstanceOf(StreamError);
		expect((err as StreamError).code).toBe(StreamCode.Unroutable);

		found.close();
		missing.close();
		broadcast.close();
		client.abort();
		server.abort();
		serverOrigin.close();
		clientOrigin.close();
	},
);

test.each([Ietf.ALPN.DRAFT_18])(
	"%s: closing an announce consumer before the namespace answer ends the peer's stream",
	async (alpn) => {
		// The peer never answers, and returns only once the request stream closes.
		let started = 0;
		let ended = 0;
		spyOn(IetfPublisher.prototype, "runSubscribeNamespace").mockImplementation(async (_msg, stream) => {
			started++;
			await stream.reader.closed.catch(() => {});
			ended++;
		});
		const pair = createMockTransportPair(alpn);
		const [client, server] = await Promise.all([
			connect(url, { transport: pair.client }),
			accept(pair.server, url, { publish: new OriginProducer().consume() }),
		]);

		const announced = client.wireRoutes(Path.from("room"));
		await until(() => started === 1);
		announced.close();
		await until(() => ended === 1);

		client.abort();
		server.abort();
	},
);

test("origin: a blind request ends with its session, and the next session answers a fresh one", async () => {
	using clock = manual();
	withoutDiscovery();
	const reconnectUrl = new URL("https://example.com/re-request");

	const servers: { session: { close: () => void }; origin: OriginProducer }[] = [];
	const stub = function StubWebTransport() {
		const pair = createMockTransportPair(Lite.ALPN_05);
		const serverOrigin = new OriginProducer();
		void accept(pair.server, reconnectUrl, { publish: serverOrigin.consume() }).then((session) => {
			servers.push({ session, origin: serverOrigin });
		});
		return pair.client;
	};
	const original = globalThis.WebTransport;
	globalThis.WebTransport = stub as unknown as typeof WebTransport;
	onTestFinished(() => (globalThis.WebTransport = original));

	const clientOrigin = new OriginProducer();
	const reload = new Connection({
		enabled: true,
		url: reconnectUrl,
		websocket: { enabled: false },
		backoff: { initial: Duration.millis(10), multiplier: 1, max: Duration.millis(10) },
		consume: clientOrigin,
		share: false,
	});

	const request = clientOrigin.request(Path.from("standing"));

	try {
		const first = await waitFor(request.active, (b) => b !== undefined);

		// The answering session dies once healthy, and the request it answered ends with it: the
		// next session is another publisher identity as far as anything here can tell.
		await clock.advance(Duration.millis(1000));
		servers[0]?.session.close();
		await Promise.resolve(request.closed);
		expect(request.active.peek()).toBeUndefined();

		// The next session answers a fresh request, once the reconnect delay passes.
		const fresh = clientOrigin.request(Path.from("standing"));
		await clock.drive(waitFor(fresh.active, (b) => b !== undefined));
		expect(fresh.active.peek()).not.toBe(first);
		fresh.close();
	} finally {
		request.close();
		reload.close();
		clientOrigin.close();
	}
});

test("origin: a reactive handle follows announcements across a republish", async () => {
	using clock = manual();
	const pair = createMockTransportPair(Lite.ALPN_05);
	const serverOrigin = new OriginProducer();
	const clientOrigin = new OriginProducer();

	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client, consume: clientOrigin }),
		accept(pair.server, url, { publish: serverOrigin.consume() }),
	]);

	const watch = clientOrigin.follow(Path.from("show"));

	// Nothing published yet: the handle waits instead of subscribing blind.
	await clock.advance(Duration.millis(5));
	expect(watch.active.peek()).toBeUndefined();

	// The publish resolves it through the wire.
	const first = publish(serverOrigin, Path.from("show"));
	await until(() => watch.active.peek() !== undefined);
	const held = watch.active.peek();

	// A republish swaps the active consumer without closing the request.
	const second = publish(serverOrigin, Path.from("show"));
	await waitFor(watch.active, (b) => b !== undefined && b !== held);
	expect(watch.closed.peek()).toBeUndefined();

	second.close();
	first.close();
	await waitFor(watch.active, (b) => b === undefined);
	expect(watch.closed.peek()).toBeUndefined();

	watch.close();
	client.abort();
	server.abort();
	serverOrigin.close();
	clientOrigin.close();
});

test("origin: overlapping sessions carrying one path fail over", async () => {
	using clock = manual();
	// Two live relays announce the same broadcast into one origin, the redundant-relay
	// shape (and the GOAWAY drain shape, where old and new sessions briefly overlap).
	const clientOrigin = new OriginProducer();

	const setup = async () => {
		const pair = createMockTransportPair(Lite.ALPN_05);
		const serverOrigin = new OriginProducer();
		const [client, server] = await Promise.all([
			connect(url, { transport: pair.client, consume: clientOrigin }),
			accept(pair.server, url, { publish: serverOrigin.consume() }),
		]);
		const broadcast = publish(serverOrigin, Path.from("redundant"));
		const serving = (async () => {
			for (;;) {
				const req = await wireOf(broadcast).requested();
				if (!req) break;
				req.accept({ timescale: Timescale.MILLI }).writeFrame(textFrame("still here"));
			}
		})();
		return { client, server, serverOrigin, broadcast, serving };
	};

	const watching = clientOrigin.wireRoutes();
	const first = await setup();
	const second = await setup();

	const reader = clientOrigin.consume();
	await until(() => wireOf(reader).routes(Path.from("redundant")));

	// The newer session dies; the older one still carries the path and must keep serving.
	second.client.abort();
	second.server.abort();
	await clock.advance(Duration.millis(50));

	const remote = await routed(reader, Path.from("redundant"));
	const track = remote.track("chat").subscribe().ordered();
	expect(await track.readFrame().then(frameText)).toBe("still here");

	track.close();
	remote.close();
	watching.close();
	first.broadcast.close();
	await first.serving;
	first.client.abort();
	first.server.abort();
	first.serverOrigin.close();
	second.serverOrigin.close();
	second.broadcast.close();
	clientOrigin.close();
});

test("origin: a standby session answers a fresh request when the answerer dies", async () => {
	const clientOrigin = new OriginProducer();

	const setup = async (payload: string) => {
		const pair = createMockTransportPair(Lite.ALPN_05);
		const serverOrigin = new OriginProducer();
		const [client, server] = await Promise.all([
			// Nothing watches, so no announce request opens: requests are the only way through.
			connect(url, { transport: pair.client, consume: clientOrigin }),
			accept(pair.server, url, { publish: serverOrigin.consume() }),
		]);
		const broadcast = publish(serverOrigin, Path.from("blind"));
		const serving = (async () => {
			for (;;) {
				const req = await wireOf(broadcast).requested();
				if (!req) break;
				req.accept({ timescale: Timescale.MILLI }).writeFrame(textFrame(payload));
			}
		})();
		return { client, server, serverOrigin, broadcast, serving };
	};

	// The first session answers the standing request; the second attaches as a standby.
	const request = clientOrigin.request(Path.from("blind"));
	const answerer = await setup("from answerer");
	await until(() => request.active.peek() !== undefined);
	const standby = await setup("from standby");

	// The answering session dies while the standby stays connected: the request it answered
	// ends with it, and the standby answers a fresh one without waiting for a new session.
	answerer.client.abort();
	answerer.server.abort();
	await until(() => request.closed.peek() !== undefined);
	const fresh = clientOrigin.request(Path.from("blind"));
	await until(() => fresh.active.peek() !== undefined);

	const front = fresh.active.peek();
	const track = front?.track("chat").subscribe().ordered();
	if (!track) throw new Error("expected a track from the standby");
	expect(await track.readFrame().then(frameText)).toBe("from standby");

	track.close();
	fresh.close();
	request.close();
	standby.broadcast.close();
	await standby.serving;
	standby.client.abort();
	standby.server.abort();
	standby.serverOrigin.close();
	answerer.serverOrigin.close();
	answerer.broadcast.close();
	clientOrigin.close();
});

test("create then announce is discoverable on the wire", async () => {
	const pair = createMockTransportPair(Lite.ALPN_06);
	const origin = new OriginProducer();

	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const announced = client.wireRoutes();
	const broadcastRoute = origin.route(Path.from("later"), { hidden: true });
	const broadcast = broadcastRoute.broadcast;
	defined(broadcast.createTrack("chat", { timescale: Timescale.MILLI }));

	const pending = announced.next();
	broadcastRoute.announce();
	const entry = await pending;
	expect(entry?.prefix).toBe("later" as Path.Valid);
	expect(entry?.kind).toBe("start");

	announced.close();
	broadcast.close();
	client.abort();
	server.abort();
	origin.close();
});

test.each([Lite.ALPN_06, Lite.ALPN_07, Ietf.ALPN.DRAFT_18, Ietf.ALPN.DRAFT_22])(
	"a held answer's first subscribe succeeds on %s without an exact route",
	async (protocol) => {
		const pair = createMockTransportPair(protocol);
		const origin = new OriginProducer();
		const consumer = new OriginProducer();
		const handle = origin.claim(Path.empty());
		const held = new BroadcastProducer();
		defined(held.createTrack("chat", { timescale: Timescale.MILLI })).writeFrame(textFrame("hello"));
		const serving = (async () => {
			for await (const request of handle.requested()) request.serve(held.consume());
		})();
		const [client, server] = await Promise.all([
			connect(url, { transport: pair.client, consume: consumer }),
			accept(pair.server, url, { publish: origin.consume() }),
		]);
		const requested = consumer.request(Path.from("live/cam"));
		const remote = await waitFor(requested.active, (broadcast) => broadcast !== undefined);
		if (!remote) throw new Error("request did not resolve");
		const track = remote.track("chat").subscribe().ordered();
		expect(await track.readFrame().then(frameText)).toBe("hello");
		expect(wireOf(origin.consume()).advertised.peek()?.has(Path.from("live/cam"))).toBe(false);
		track.close();
		requested.close();
		handle.close();
		await serving;
		held.close();
		client.abort();
		server.abort();
		origin.close();
		consumer.close();
	},
);

// A job's route carries an identity of its own, so its first subscription through the claim is
// reset rather than spliced onto another stream, on every wire, and the next request reads the job.
test.each([Lite.ALPN_06, Lite.ALPN_07, Ietf.ALPN.DRAFT_18, Ietf.ALPN.DRAFT_22])(
	"publishing a job resets its first subscribe through the claim on %s",
	async (protocol) => {
		const pair = createMockTransportPair(protocol);
		const origin = new OriginProducer();
		const consumer = new OriginProducer();
		const path = Path.from("live/cam");
		const handle = origin.claim(Path.empty());
		const serving = (async () => {
			const requests = handle.requested();
			const request = (await requests.next()).value;
			if (!request) throw new Error("missing job request");
			const job = request.route({ hidden: true });
			job.broadcast.createTrack("chat", { timescale: Timescale.MILLI }).writeFrame(textFrame("job"));
			job.announce();
			return job;
		})();
		const [client, server] = await Promise.all([
			connect(url, { transport: pair.client, consume: consumer }),
			accept(pair.server, url, { publish: origin.consume() }),
		]);
		const requested = consumer.request(path);
		const remote = await waitFor(requested.active, (broadcast) => broadcast !== undefined);
		if (!remote) throw new Error("request did not resolve");
		const track = remote.track("chat").subscribe().ordered();
		await expect(track.readFrame().then(frameText)).rejects.toBeInstanceOf(Error);
		const job = await serving;
		expect(job.identity).not.toBe(handle.identity);

		const next = consumer.request(path);
		const answer = await waitFor(next.active, (broadcast) => broadcast !== undefined && broadcast !== remote);
		const again = answer?.track("chat").subscribe().ordered();
		expect(await again?.readFrame().then(frameText)).toBe("job");

		again?.close();
		track.close();
		next.close();
		requested.close();
		handle.close();
		job.close();
		client.abort();
		server.abort();
		origin.close();
		consumer.close();
	},
);

// On lite-07 a follower resolved through the claim moves onto the job's route, a stream of its own.
test("a follower through a claim moves onto its job's route on lite-07", async () => {
	const pair = createMockTransportPair(Lite.ALPN_07);
	const origin = new OriginProducer();
	const consumer = new OriginProducer();
	const path = Path.from("live/cam");
	const handle = origin.claim(Path.empty());
	const serving = (async () => {
		const requests = handle.requested();
		const request = (await requests.next()).value;
		if (!request) throw new Error("missing job request");
		const job = request.route({ hidden: true });
		job.broadcast
			.createTrack("chat", { timescale: Timescale.MILLI })
			.writeFrame(textFrame("job", Timestamp.fromMillis(0)));
		job.announce();
		return job;
	})();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client, consume: consumer }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);
	const followed = consumer.follow(path);
	const remote = await waitFor(followed.active, (broadcast) => broadcast !== undefined);
	expect(remote?.identity).toBe(handle.identity);
	const track = remote?.track("chat").subscribe().ordered();
	await expect(track?.readFrame().then(frameText)).rejects.toBeInstanceOf(Error);
	const job = await serving;

	const moved = await waitFor(followed.active, (broadcast) => broadcast?.identity === job.identity);
	const again = moved?.track("chat").subscribe().ordered();
	expect(await again?.readFrame().then(frameText)).toBe("job");
	expect(followed.closed.peek()).toBeUndefined();

	again?.close();
	track?.close();
	followed.close();
	handle.close();
	job.close();
	client.abort();
	server.abort();
	origin.close();
	consumer.close();
});

// The peer's close code a killed session carries.
const DEATH = SessionCode.app(7);

/**
 * Serve one track with a group left open, kill the publisher's session once the subscriber has
 * read into it, and return how the subscriber's track ended.
 */
async function runSessionDeath(
	protocol: string,
	versions?: string[],
	kill: "death" | "remote" | "local" = "death",
): Promise<[Error | null, Error | null, Position | undefined]> {
	using clock = manual();
	const pair = createMockTransportPair(protocol);
	const origin = new OriginProducer();

	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { versions, publish: origin.consume() }),
	]);

	const broadcast = publish(origin, Path.from("test"));
	const serving = (async () => {
		for (;;) {
			const req = await wireOf(broadcast).requested();
			if (!req) break;
			hooks.appendNext(req.accept({ timescale: Timescale.MILLI })).writeFrame(textFrame("head"));
		}
	})();

	const remote = wireOf(client).consume(Path.from("test"));
	const track = remote.track("video").subscribe();
	const group = await track.recvGroup();
	if (!group) throw new Error("missing group");
	expect(await group.readFrame().then(frameText)).toBe("head");

	if (kill === "local") client.close();
	// The track is live, so the drain runs to its deadline and closes anyway.
	else if (kill === "remote") void server.close().catch(() => {});
	else pair.server.close({ closeCode: DEATH, reason: "killed" });
	const groupEnd = Promise.resolve(group.closed);
	const closed = await clock.drive(
		withTimeout(Promise.resolve(track.closed), Duration.millis(2000), "the track never ended"),
	);

	broadcast.close();
	await serving;
	remote.close();
	client.abort();
	server.abort();
	origin.close();
	return [
		closed,
		await clock.drive(withTimeout(groupEnd, Duration.millis(2000), "the group never ended")),
		hooks.subscriberEnd(track),
	];
}

for (const [name, protocol, version] of [
	["lite draft-03", Lite.ALPN_03, undefined],
	["lite draft-05", Lite.ALPN_05, undefined],
	["ietf draft-18", Ietf.ALPN.DRAFT_18, undefined],
] as const) {
	test(`integration: ${name} ends a track with its session's error`, async () => {
		const [closed, groupEnd] = await runSessionDeath(protocol, version);
		expect(closed).toBeInstanceOf(SessionError);
		expect((closed as SessionError).code).toBe(DEATH);
		expect(groupEnd).toBeInstanceOf(SessionError);
		expect((groupEnd as SessionError).code).toBe(DEATH);
	});
	// A clean close cuts off the track and its open group, and a local close reads exactly as
	// the remote one does. It declares no end, so a resumed reader's replacement route
	// continues past it.
	for (const kill of ["remote", "local"] as const) {
		test(`integration: ${name} cancels the track on a ${kill} session close`, async () => {
			const [closed, groupEnd, end] = await runSessionDeath(protocol, version, kill);
			expect(closed).toBeInstanceOf(SessionError);
			expect((closed as SessionError).code).toBe(SessionCode.Cancel);
			expect(groupEnd).toBeInstanceOf(SessionError);
			expect((groupEnd as SessionError).code).toBe(SessionCode.Cancel);
			expect(end).toBeUndefined();
		});
	}
}

// On lite-05+ the subscribe stream carries responses until its FIN, so a reset of it is how the
// publisher ends a subscription with an error, and the track ends with that error.
test("integration: lite draft-05 ends a track with the publisher's reset", async () => {
	const pair = createMockTransportPair(Lite.ALPN_05);
	const origin = new OriginProducer();

	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);

	const broadcast = publish(origin, Path.from("test"));
	const served: TrackProducer[] = [];
	const serving = (async () => {
		for (;;) {
			const req = await wireOf(broadcast).requested();
			if (!req) break;
			const producer = req.accept({ timescale: Timescale.MILLI });
			hooks.appendNext(producer).writeFrame(textFrame("head"));
			served.push(producer);
		}
	})();

	const remote = wireOf(client).consume(Path.from("test"));
	const track = remote.track("video").subscribe();
	const group = await track.recvGroup();
	expect(await group?.readFrame().then(frameText)).toBe("head");

	const reset = StreamCode.app(6);
	for (const producer of served) hooks.abortTrack(producer, new StreamError(reset));
	const closed = await withTimeout(Promise.resolve(track.closed), Duration.millis(2000), "the track never ended");
	expect(closed).toBeInstanceOf(StreamError);
	expect((closed as StreamError).code).toBe(reset);

	broadcast.close();
	await serving;
	remote.close();
	client.abort();
	server.abort();
	origin.close();
});

test.each([Lite.ALPN_06, Lite.ALPN_07, Ietf.ALPN.DRAFT_22])(
	"integration: %s streams a frame across segments",
	async (protocol) => {
		const MiB = SEGMENT_BYTES;
		const size = 3 * MiB + 7;
		const byte = (offset: number) => (offset * 7 + 3) % 251;
		const pair = createMockTransportPair(protocol);
		const origin = new OriginProducer();
		const [client, server] = await Promise.all([
			connect(url, { transport: pair.client }),
			accept(pair.server, url, { publish: origin.consume() }),
		]);

		const broadcast = publish(origin, Path.from("test"));
		const serving = (async () => {
			const request = await wireOf(broadcast).requested();
			if (!request) return;
			const track = request.accept({ timescale: Timescale.MILLI });
			const frame = track.appendFrame({ size, timestamp: Timestamp.fromMillis(5) });
			for (let written = 0; written < size; ) {
				const chunk = new Uint8Array(Math.min(size - written, MiB + 13));
				for (let i = 0; i < chunk.byteLength; i++) chunk[i] = byte(written + i);
				frame.write(chunk);
				written += chunk.byteLength;
				await yieldNow();
			}
			const group = frame.finish();
			group.writeFrame(textFrame("after", Timestamp.fromMillis(6)));
			group.finish();
		})();

		const remote = wireOf(client).consume(Path.from("test"));
		const subscriber = remote.track("video").subscribe();
		const group = await subscriber.recvGroup();
		const frame = await group?.nextFrame();
		expect(frame?.size).toBe(size);
		let read = 0;
		for (let chunk = await frame?.readChunk(); chunk; chunk = await frame?.readChunk()) {
			expect(chunk[0]).toBe(byte(read));
			expect(chunk[chunk.byteLength - 1]).toBe(byte(read + chunk.byteLength - 1));
			read += chunk.byteLength;
		}
		expect(read).toBe(size);
		expect(new TextDecoder().decode((await group?.readFrame())?.payload)).toBe("after");

		await serving;
		subscriber.close();
		remote.close();
		broadcast.close();
		client.abort();
		server.abort();
	},
	30_000,
);

// A local writer may create a frame of any size, but a receiver refuses one past the cap at its
// header instead of holding every chunk until the frame joins.
test.each([Lite.ALPN_06, Lite.ALPN_07, Ietf.ALPN.DRAFT_22])(
	"integration: %s refuses a received frame larger than 32 MiB",
	async (protocol) => {
		const pair = createMockTransportPair(protocol);
		const origin = new OriginProducer();
		const [client, server] = await Promise.all([
			connect(url, { transport: pair.client }),
			accept(pair.server, url, { publish: origin.consume() }),
		]);

		// A whole group first, so the oversized one arrives live rather than through a join's head.
		const live = Promise.withResolvers<void>();
		const broadcast = publish(origin, Path.from("test"));
		const serving = (async () => {
			const request = await wireOf(broadcast).requested();
			if (!request) return;
			const track = request.accept({ timescale: Timescale.MILLI });
			track.appendGroup(textFrame("head", Timestamp.fromMillis(1))).finish();
			await live.promise;
			// Only the header and one chunk: the receiver must refuse before the rest arrives.
			const frame = track.appendFrame({ size: MAX_FRAME_BYTES + 1, timestamp: Timestamp.fromMillis(5) });
			frame.write(new Uint8Array(SEGMENT_BYTES));
		})();

		const remote = wireOf(client).consume(Path.from("test"));
		const subscriber = remote.track("video").subscribe();
		expect(await (await subscriber.recvGroup())?.readFrame().then(frameText)).toBe("head");
		// The IETF header fails before a reader can take the group. Observe the
		// receiver stopping that stream while the payload is still incomplete.
		if (protocol === Ietf.ALPN.DRAFT_22) {
			const stopped = Promise.withResolvers<unknown>();
			const stop = Reader.prototype.stop;
			spyOn(Reader.prototype, "stop").mockImplementation(function (this: Reader, reason) {
				if (reason instanceof FrameTooLarge) stopped.resolve(reason);
				stop.call(this, reason);
			});
			live.resolve();
			expect(await stopped.promise).toBeInstanceOf(FrameTooLarge);
			expect(subscriber.tryRecvGroup()).toBeUndefined();
		} else {
			live.resolve();
			const group = await subscriber.recvGroup();
			await expect(Promise.resolve(group?.readFrame())).rejects.toBeInstanceOf(FrameTooLarge);
		}

		await serving;
		subscriber.close();
		remote.close();
		broadcast.close();
		client.abort();
		server.abort();
	},
	10_000,
);

// A qmux session pair negotiating `protocol` over an in-memory socket at the `qmux` draft, the client
// letting the server open `maxStreams` streams of each kind. The client opens every bidirectional
// stream, so a small limit bounds only the server's group streams.
function qmuxPair(
	protocol: string,
	maxStreams: number,
	qmux = "qmux-01",
	serverGrant?: number,
): { client: Qmux; server: Qmux } {
	const socket = (readable: ReadableStream<Uint8Array>, writable: WritableStream<Uint8Array>) => {
		const closed = Promise.withResolvers<{ closeCode: number; reason: string }>();
		return {
			url: "",
			opened: Promise.resolve({ readable, writable, extensions: "", protocol: `${qmux}.${protocol}` }),
			closed: closed.promise,
			close: () => closed.resolve({ closeCode: 1000, reason: "" }),
		};
	};
	// Copied, since a sender may reuse its buffer once a write resolves.
	const pipe = () =>
		new TransformStream<Uint8Array, Uint8Array>({ transform: (chunk, c) => c.enqueue(chunk.slice()) });
	const up = pipe();
	const down = pipe();
	const client = new Qmux(socket(down.readable, up.writable), { config: { idleTimeout: null, maxStreams } });
	const server = Qmux.accept(socket(up.readable, down.writable), {
		config: { idleTimeout: null, maxStreams: serverGrant },
	});
	return { client, server };
}

// Shorter than lite-07 waits on credit that may still return.
const WAITING = Duration.millis(1_000);
// Longer than lite-07 waits on credit that stopped returning.
const STALLED = Duration.millis(60_000);

// A lite-07 viewer of tracks "0" onward over qmux, whose publisher grants `grant` bidirectional
// streams. Mirrors the Rust `Lite07` fixture.
async function lite07(grant: number, tracks: number) {
	const pair = qmuxPair(Lite.ALPN_07, grant, "qmux-01", grant);
	await Promise.all([pair.client.ready, pair.server.ready]);
	const origin = new OriginProducer();
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: origin.consume() }),
	]);
	const broadcast = publish(origin, Path.from("live"));
	const producers = Array.from({ length: tracks }, (_, i) =>
		defined(broadcast.createTrack(String(i), { timescale: Timescale.MILLI, maxAge: null })),
	);
	const remote = wireOf(client).consume(Path.from("live"));
	const readers: ReturnType<ReturnType<typeof remote.track>["subscribe"]>[] = [];
	return {
		producers,
		// Write a group to each track.
		append() {
			for (const producer of producers) producer.writeFrame(textFrame("hello"));
		},
		// Subscribe to track `i`, held until the fixture closes.
		subscribe(i: number) {
			const reader = remote.track(String(i)).subscribe();
			readers.push(reader);
			return reader;
		},
		[Symbol.dispose]() {
			for (const reader of readers) reader.close();
			remote.close();
			broadcast.close();
			client.abort();
			server.abort();
		},
	};
}

// Whether `group`, a subscription's first, arrived or failed for stream credit within `within`.
async function outcome(group: Promise<unknown>, clock: Manual, within = STALLED): Promise<"served" | "refused"> {
	expect(await settlesWithin(group, clock, within)).toBe(true);
	return group.then(
		() => "served",
		(err: unknown) => {
			if (err instanceof StreamCredit) return "refused";
			throw err;
		},
	);
}

// AUTH holds one of the peer's bidirectional streams and each subscription another, and a TRACK one
// more until its SUBSCRIBE answers, so subscriptions past `grant - 2` fail. Each reads its first
// group before the next asks, so its TRACK has retired. Mirrors the Rust
// `lite07_subscription_grant_boundary`.
test(
	"integration: lite-07 subscription grant boundary",
	async () => {
		using clock = manual();
		const grant = process.env.MOQ_FULL_STREAM_GRANT ? 10_000 : 4;
		using lite = await lite07(grant, grant);
		lite.append();
		for (let i = 0; i < grant; i++) {
			const result = await outcome(lite.subscribe(i).recvGroup(), clock);
			expect(result).toBe(i < grant - 2 ? "served" : "refused");
		}
	},
	process.env.MOQ_FULL_STREAM_GRANT ? { timeout: 3_600_000 } : {},
);

// A burst of lite-07 subscriptions takes returning credit in waves as each TRACK retires: as many as
// the grant holds succeed, and only the rest fail. Mirrors the Rust `a_lite07_burst_fills_the_grant`.
test.each([6, 8])("integration: a lite-07 burst of %i fills a grant of 8", async (burst) => {
	using clock = manual();
	const grant = 8;
	using lite = await lite07(grant, burst);
	lite.append();
	const settled = Promise.allSettled(Array.from({ length: burst }, (_, i) => lite.subscribe(i).recvGroup()));
	expect(await settlesWithin(settled, clock, STALLED)).toBe(true);
	const results = await settled;
	for (const result of results) if (result.status === "rejected") expect(result.reason).toBeInstanceOf(StreamCredit);
	expect(results.filter((result) => result.status === "fulfilled")).toHaveLength(grant - 2);
});

// A subscription taking the place of one just closed waits for its credit to return rather than
// failing. Mirrors the Rust `an_abandoned_setup_returns_credit_with_the_publisher_still_live`.
test("integration: a lite-07 subscription swapped in at the grant waits for returning credit", async () => {
	using clock = manual();
	using lite = await lite07(4, 3);
	lite.append();
	const first = lite.subscribe(0);
	expect(await outcome(first.recvGroup(), clock, Duration.ZERO)).toBe("served");
	expect(await outcome(lite.subscribe(1).recvGroup(), clock, Duration.ZERO)).toBe("served");
	first.close();
	expect(await outcome(lite.subscribe(2).recvGroup(), clock, WAITING)).toBe("served");
});

// A lite-07 subscription waiting on credit that stopped returning fails: a live join on an empty
// track holds its TRACK open for the first group. That group retires the TRACK, whose credit serves
// a later subscription. Mirrors the Rust `a_lite07_subscription_fails_once_credit_stops_returning`.
test("integration: a lite-07 subscription fails once credit stops returning", async () => {
	using clock = manual();
	// AUTH, the first subscription's SUBSCRIBE and TRACK, and the second's TRACK.
	using lite = await lite07(4, 3);
	const first = lite.subscribe(0).recvGroup();
	await clock.advance(WAITING);
	expect(await outcome(lite.subscribe(1).recvGroup(), clock)).toBe("refused");
	lite.append();
	expect(await outcome(first, clock, Duration.ZERO)).toBe("served");
	expect(await outcome(lite.subscribe(2).recvGroup(), clock, WAITING)).toBe("served");
});

// This bare wire subscriber sees TOO_FAR_BEHIND and fetches the group explicitly.
// A routed Origin reader recovers on the original handle. The reset delivers the
// header as RESET_STREAM_AT on qmux-02 and ahead of a plain reset on qmux-01.
test.each([
	{ alpn: Lite.ALPN_07, qmux: "qmux-01", routed: false },
	{ alpn: Lite.ALPN_07, qmux: "qmux-02", routed: false },
	{ alpn: Lite.ALPN_07, qmux: "qmux-02", routed: true },
	{ alpn: Lite.ALPN_06, qmux: "qmux-02", routed: true },
])(
	"integration: $alpn over $qmux recovers a group reset to make room (routed=$routed)",
	async ({ alpn, qmux, routed }) => {
		using clock = manual();
		// Advance the clock until `work` settles: a waiting open makes room once it has waited about a
		// round trip.
		const settled = async <T>(work: Promise<T>, what: string): Promise<T> => {
			for (let i = 0; i < 100; i++) if (await settlesWithin(work, clock, Duration.millis(10))) return work;
			throw new Error(`${what} never settled`);
		};
		// One unidirectional stream of credit, so a newer group's open must reset the older one.
		const pair = qmuxPair(alpn, 1, qmux);
		// The server learns the negotiated protocol once its socket opens.
		await Promise.all([pair.client.ready, pair.server.ready]);
		const origin = new OriginProducer();
		const front = routed ? new Front() : undefined;
		const [client, server] = await Promise.all([
			connect(url, { transport: pair.client }),
			accept(pair.server, url, { publish: origin.consume() }),
		]);
		const broadcast = publish(origin, Path.from("live"));
		// Kept, so the older group is never too old for the subscription.
		const producer = defined(broadcast.createTrack("0", { timescale: Timescale.MILLI, maxAge: null }));
		// Supply a stable route explicitly. Legacy announcements mint an identity
		// that cannot be re-requested safely, and discovery itself uses credit.
		const wire = wireOf(client).consume(Path.from("live"));
		front?.serve(wire);
		const remote = front?.consumer ?? wire;
		const subscriber = remote
			.track("0")
			.subscribe(withMax({ order: "descending", delay: { max: Duration.millis(30_000) } }));
		try {
			// Unfinished, so its stream holds the only credit until the newer group resets it.
			// Its frames stay below the newer group's start.
			const older = hooks.appendNext(producer);
			older.writeFrame(textFrame("a", Timestamp.fromMillis(0)));
			const reset = await settled(subscriber.recvGroup(), "the older group");
			if (!reset) throw new Error("no older group");
			expect(reset.start).toBe(0n);
			expect(await settled(reset.readFrame().then(frameText), "its first frame")).toBe("a");

			const newer = hooks.appendNext(producer);
			newer.writeFrame(textFrame("new", Timestamp.fromMillis(1)));
			newer.finish();
			const group = await settled(subscriber.recvGroup(), "the newer group taking the older one's credit");
			expect(group?.start).toBe(1n);
			if (!routed)
				expect(await settled(Promise.resolve(reset.closed), "the older group's end")).toMatchObject({
					code: StreamCode.TooFarBehind,
				});

			older.writeFrame(textFrame("b", Timestamp.fromMillis(0)));
			older.finish();
			if (routed) {
				expect(await settled(reset.readFrame().then(frameText), "the missing suffix")).toBe("b");
				expect(await settled(reset.readFrame(), "the recovered end")).toBeUndefined();
				return;
			}
			const fetched = await settled(remote.track("0").fetchGroup(0n), "the fetch of the dropped group");
			const frames: string[] = [];
			for (;;) {
				const frame = await settled(fetched.readFrame().then(frameText), "the fetched group");
				if (frame === undefined) break;
				frames.push(frame);
			}
			expect(frames).toEqual(["a", "b"]);
		} finally {
			subscriber.close();
			front?.consumer.close();
			wire.close();
			broadcast.close();
			client.abort();
			server.abort();
		}
	},
);

// Out of credit, a late group that ranks below the stream holding it waits for credit without
// holding back a newer group that outranks that stream. Mirrors the Rust
// `a_waiting_late_group_lets_a_newer_group_through`.
for (const alpn of [Lite.ALPN_06, Lite.ALPN_07]) {
	test(`integration: ${alpn} lets a newer group past a late one waiting for credit`, async () => {
		using clock = manual();
		const settled = async <T>(work: Promise<T>, what: string): Promise<T> => {
			for (let i = 0; i < 100; i++) if (await settlesWithin(work, clock, Duration.millis(10))) return work;
			throw new Error(`${what} never settled`);
		};
		const pair = qmuxPair(alpn, 1);
		await Promise.all([pair.client.ready, pair.server.ready]);
		const origin = new OriginProducer();
		const [client, server] = await Promise.all([
			connect(url, { transport: pair.client }),
			accept(pair.server, url, { publish: origin.consume() }),
		]);
		const broadcast = publish(origin, Path.from("live"));
		const producer = defined(broadcast.createTrack("0", { timescale: Timescale.MILLI, maxAge: null }));
		const remote = wireOf(client).consume(Path.from("live"));
		const subscriber = remote
			.track("0")
			.subscribe(withMax({ order: "descending", delay: { max: Duration.millis(30_000) } }));
		try {
			// Unfinished, so its stream holds the only credit.
			// Each group stamped in sequence order, since the track checks a late group's start.
			const at = (key: bigint) => Timestamp.fromMillis(1_000 + Number(key));
			const held = hooks.createEmpty(producer, 2n);
			held.writeFrame(textFrame("held", at(2n)));
			expect((await settled(subscriber.recvGroup(), "the held group"))?.start).toBe(2n);

			// Late and below the held stream: it waits for credit it cannot make room for.
			const late = hooks.createEmpty(producer, 0n);
			late.writeFrame(textFrame("late", at(0n)));
			late.finish();

			const newer = hooks.createEmpty(producer, 3n);
			newer.writeFrame(textFrame("new", at(3n)));
			newer.finish();
			// lite-07 may fill the late group by a fetch first; only group 3 must not wait behind it.
			for (;;) {
				const group = await settled(subscriber.recvGroup(), "the newer group past the late one");
				if (!group) throw new Error("the subscription ended");
				if (group.start === 3n) break;
				expect(group.start).toBe(0n);
			}
		} finally {
			subscriber.close();
			remote.close();
			broadcast.close();
			client.abort();
			server.abort();
		}
	});
}

// One encoder publishing over two connections follows the lowest slice among those whose peer
// reads its track, so a reader leaving the narrower one, or the narrower one closing, hands the
// encoder the wider one's slice instead of stranding it.
test.each([Lite.ALPN_07, Ietf.ALPN.DRAFT_22])(
	"integration: %s lowest follows the connections reading",
	async (alpn) => {
		const origin = new OriginProducer();
		const path = Path.from("test");
		const broadcast = publish(origin, path);
		const producer = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));

		const link = async (rate: number) => {
			const pair = createMockTransportPair(alpn);
			const allocator = new Allocator(new Signal<number | undefined>(rate));
			const [client, server] = await Promise.all([
				connect(url, { transport: pair.client, publish: origin.consume(), allocator }),
				accept(pair.server, url),
			]);
			return { allocator, client, server, remote: wireOf(server).consume(path) };
		};
		const primary = await link(2_000_000);
		const backup = await link(5_000_000);

		const reservation = Allocator.lowest([primary.allocator, backup.allocator]).reserve(
			producer.demand(),
			10_000_000,
		);
		const rate = (expected: number) =>
			withTimeout(
				waitFor(reservation.rate, (rate) => rate === expected),
				Duration.millis(5_000),
				`rate ${expected}`,
			);

		const fromPrimary = primary.remote.track("video").subscribe();
		const fromBackup = backup.remote.track("video").subscribe();
		await rate(2_000_000);

		// The primary's reader left: only the backup's slice caps the encoder.
		fromPrimary.close();
		await rate(5_000_000);

		const again = primary.remote.track("video").subscribe();
		await rate(2_000_000);

		// Losing the primary connection takes its readers with it, handing the encoder the backup's slice.
		primary.client.abort();
		await rate(5_000_000);

		reservation.close();
		again.close();
		fromBackup.close();
		broadcast.close();
		primary.remote.close();
		backup.remote.close();
		backup.client.abort();
		primary.server.abort();
		backup.server.abort();
		primary.allocator.close();
		backup.allocator.close();
	},
);

// A live reader sharing a cold copy with a reader of all history gets only the groups within its max age
// of the largest its upstream reported, however the older ones land: each is the newest held when it
// lands oldest first. One whose end has yet to land is handed out rather than held, and expires once its end
// or a successor does. Mirrors the Rust
// `a_live_reader_sharing_a_cold_copy_with_history_gets_only_fresh_groups`.
test("lite-07 a live reader sharing a cold copy with history gets only fresh groups", async () => {
	const starts = [0n, 1000n, 2000n, 3000n, 4000n];
	for (const end of ["next", "short", "unsaid"]) {
		for (const burst of [false, true]) {
			for (const liveFirst of [false, true]) {
				const label = `end=${end}, burst=${burst}, liveFirst=${liveFirst}`;
				using clock = manual();
				const pair = createMockTransportPair(Lite.ALPN_07);
				const origin = new OriginProducer();
				const [client, server] = await Promise.all([
					connect(url, { transport: pair.client }),
					accept(pair.server, url, { publish: origin.consume() }),
				]);
				const broadcast = publish(origin, Path.from("live"));
				const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
				for (const start of starts) {
					const group = hooks.appendEmpty(track, Timestamp.fromMillis(Number(start)));
					group.writeFrame(textFrame("x", Timestamp.fromMillis(Number(start))));
					if (end === "unsaid") group.finish();
					else group.finishAt(start + (end === "next" ? 1000n : 10n));
				}
				// The sessions' own streams go through first.
				await clock.advance(Duration.millis(1000));
				pair.server.holdUnis();
				const remote = wireOf(client).consume(Path.from("live"));
				const readers: { close(): void }[] = [];
				const read = async (max: Duration | null) => {
					const reader = remote.track("video").subscribe(withMax({ order: "ascending", delay: { max } }));
					readers.push(reader);
					const got: GroupConsumer[] = [];
					void (async () => {
						for (let group = await reader.recvGroup(); group; group = await reader.recvGroup())
							got.push(group);
					})().catch(() => {});
					await clock.advance(Duration.millis(10));
					return got;
				};
				const live = Duration.millis(1500);
				const first = await read(liveFirst ? live : null);
				const second = await read(liveFirst ? null : live);
				const [fresh, all] = liveFirst ? [first, second] : [second, first];
				while (!burst && pair.server.heldUnis() > 0) {
					pair.server.releaseOldestUni();
					await clock.advance(Duration.millis(10));
				}
				pair.server.release();
				// Within the budget still, so only media time expires a group held.
				await clock.advance(Duration.millis(500));
				const sorted = (groups: GroupConsumer[]) =>
					groups
						.filter((group) => group.expired.peek() === undefined)
						.map((group) => group.start)
						.sort((a, b) => Number(a - b));
				expect(sorted(fresh), `${label}: live`).toEqual(starts.slice(end === "short" ? 3 : 2));
				expect(sorted(all), `${label}: history`).toEqual(starts);
				for (const group of [...fresh, ...all]) group.close();
				for (const reader of readers) reader.close();
				remote.close();
				broadcast.close();
				client.abort();
				server.abort();
			}
		}
	}
});

// A group a route closed without declaring its end reaches a viewer whole, once the route taking
// over showed no more of it before the budget gave up. Its stream ends with a FIN, over both wires.
test.each([Lite.ALPN_07, Ietf.ALPN.DRAFT_18])("%s a viewer keeps a group a handover never finished", async (alpn) => {
	using clock = manual();
	const path = Path.from("live");
	const pair = createMockTransportPair(alpn);
	const relay = new OriginProducer();
	const front = new Front();
	const claim = relay.claim(path);
	const serving = (async () => {
		for await (const request of claim.requested()) request.serve(front.consumer.clone());
	})();
	const routes = [0, 1].map(() => {
		const source = new BroadcastProducer();
		// Not every version carries a reader's budget, so the track's max age is the one judged.
		const info = { timescale: Timescale.MILLI, maxAge: Duration.secs(1) };
		const track = defined(source.createTrack("video", info));
		const write = (ms: number) => {
			const group = hooks.createEmpty(track, BigInt(ms));
			group.writeFrame(textFrame(`${ms}`, Timestamp.fromMillis(ms)));
			return group;
		};
		return { source, write };
	});
	const [first, second] = routes;
	front.serve(first.source.consume());
	const [client, server] = await Promise.all([
		connect(url, { transport: pair.client }),
		accept(pair.server, url, { publish: relay.consume() }),
	]);
	const remote = wireOf(client).consume(path);
	const sub = remote.track("video").subscribe({ ranges: [{}] });
	await clock.advance(Duration.millis(10));
	const short = first.write(0);
	const group = defined(await sub.recvGroup());
	expect(frameText(await group.readFrame())).toBe("0");
	const reading = group.readFrame();

	// The next route holds the same frame, still open, when the first closes the group.
	second.write(0);
	short.finish();
	front.serve(second.source.consume());
	await clock.advance(Duration.millis(10));
	// The newer groups stay on the wire, so only the relay's budget judges this one.
	pair.server.holdUnis();
	for (const ms of [1000, 3000]) second.write(ms).finish();
	await clock.advance(Duration.millis(10));
	expect(await reading).toBeUndefined();
	expect(await group.closed).toBeNull();

	pair.server.release();
	sub.close();
	remote.close();
	client.abort();
	server.abort();
	claim.close();
	await serving;
	front.consumer.close();
	for (const { source } of routes) source.close();
	relay.close();
});
