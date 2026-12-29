import { expect, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import { type Dispose, Once } from "@moq/signals";
import { Consumer as BroadcastConsumer, Producer as BroadcastProducer } from "./broadcast.ts";
import * as cache from "./cache.ts";
import { useManualClock } from "./clock.test-util.ts";
import { defined } from "./defined.test-util.ts";
import { Dropped, NotFound, StreamCode, StreamError } from "./error.ts";
import { hooks } from "./internal.ts";
import type { Subscriber as MetaSubscriber } from "./meta.ts";
import { frameText, textFrame } from "./mock.ts";
import { Front } from "./resume.ts";
import { everyRange, withMax } from "./subscription.test-util.ts";
import { Timescale, Timestamp } from "./time.ts";
import { Producer as TrackProducer, type Request as TrackRequest } from "./track.ts";
import { unwanted } from "./util/demand.ts";
import { trackMetaOf, wireOf } from "./wire.ts";

const manual = useManualClock();

// The public API mints consumers internally (Producer.consume, the wire layers); tests act
// as a wire layer by subclassing, the same way lite's ConsumeBroadcast does.
class TestConsumer extends BroadcastConsumer {
	// biome-ignore lint/complexity/noUselessConstructor: widens the protected base constructor to public
	constructor() {
		super();
	}
}

// Observe whether an on-demand track request is pending without blocking: returns the
// next request if one has already been emitted, or undefined if none is (yet) waiting.
async function pendingRequest(broadcast: BroadcastProducer | BroadcastConsumer): Promise<TrackRequest | undefined> {
	const none = Symbol("none");
	const result = await Promise.race([wireOf(broadcast).requested(), Promise.resolve(none)]);
	return result === none ? undefined : (result as TrackRequest | undefined);
}

test("consumer dedupes repeat subscriptions onto one upstream request", async () => {
	const consumer = new TestConsumer();

	// Two subscriptions to the same track share one upstream subscription...
	const a = consumer.track("video").subscribe().ordered();
	const b = consumer.track("video").subscribe().ordered();

	const request = await pendingRequest(consumer);
	expect(request?.name).toBe("video");
	// ...so only one on-demand request is emitted for it.
	expect(await pendingRequest(consumer)).toBeUndefined();

	// Serving that single request fans out to both subscribers.
	if (!request) throw new Error("expected request");
	const producer = request.accept({ timescale: Timescale.MILLI });
	producer.writeFrame(textFrame("hello"));
	expect(await a.readFrame().then(frameText)).toBe("hello");
	expect(await b.readFrame().then(frameText)).toBe("hello");

	// A different track still opens its own request.
	consumer.track("audio").subscribe();
	expect((await pendingRequest(consumer))?.name).toBe("audio");

	// Once the shared track closes, a later subscribe re-opens it.
	producer.finish();
	producer.close();
	consumer.track("video").subscribe();
	expect((await pendingRequest(consumer))?.name).toBe("video");
});

test("a released copy answers a fetch of a group it holds, while a subscribe asks anew", async () => {
	const consumer = new TestConsumer();
	consumer.track("video").subscribe();
	const request = defined(await pendingRequest(consumer));
	const copy = request.accept({ maxAge: null });
	hooks.createEmpty(copy, 0n).finish();
	hooks.createEmpty(copy, 1n);
	copy.close();
	// Still kept once the release settled.
	await yieldNow();

	expect((await defined(wireOf(consumer).fetchGroup)("video", 0n)).start).toBe(0n);
	expect(await pendingRequest(consumer)).toBeUndefined();
	consumer.track("video").subscribe();
	expect((await pendingRequest(consumer))?.name).toBe("video");
});

test("a released relay copy answers a read of groups it holds whole, and asks upstream for any gap", async () => {
	const consumer = new TestConsumer();
	consumer.track("video").subscribe();
	const request = defined(await pendingRequest(consumer));
	const copy = request.accept({ maxAge: null });
	hooks.receiveTrack(copy);
	hooks.createEmpty(copy, 0n).finish();
	hooks.createEmpty(copy, 2n).finish();
	copy.close();
	await yieldNow();

	// Each read names its start group, as a lite-07 Position does.
	const held = consumer.track("video").subscribe({ ranges: [{ start: 2n, end: 2n }], placed: new Map([[0, 2n]]) });
	expect((await held.recvGroup())?.start).toBe(2n);
	expect(await held.recvGroup()).toBeUndefined();
	expect(await pendingRequest(consumer)).toBeUndefined();
	consumer.track("video").subscribe({ ranges: [{ start: 0n, end: 2n }], placed: new Map([[0, 0n]]) });
	expect((await pendingRequest(consumer))?.name).toBe("video");
});

test("a released relay copy whose group shed its front asks upstream for that group", async () => {
	const consumer = new TestConsumer();
	consumer.track("video").subscribe();
	const request = defined(await pendingRequest(consumer));
	const copy = request.accept({ timescale: Timescale.MILLI, maxAge: null });
	hooks.receiveTrack(copy);
	// Past the tail budget the group sheds its front, so the copy no longer holds it whole.
	const group = hooks.createEmpty(copy, 0n);
	for (let i = 0; i < 40; i++)
		group.writeFrame({ payload: new Uint8Array(1024 * 1024), timestamp: Timestamp.fromMillis(0) });
	group.finish();
	copy.close();
	await yieldNow();

	consumer.track("video").subscribe({ ranges: [{ start: 0n, end: 0n }] });
	expect((await pendingRequest(consumer))?.name).toBe("video");
});

test("a released relay copy asks upstream for a time read whose containing group it no longer holds whole", async () => {
	const consumer = new TestConsumer();
	consumer.track("video").subscribe();
	const request = defined(await pendingRequest(consumer));
	const copy = request.accept({ timescale: Timescale.MILLI, maxAge: null });
	hooks.receiveTrack(copy);
	// Group 1000's end proves no group starts inside [1001, 1400), as GROUP_END skips them, but past
	// the tail budget the group sheds its front, so time 1200 lies in a group the copy no longer
	// holds whole.
	const group = hooks.createEmpty(copy, 1000n);
	for (let i = 0; i < 40; i++)
		group.writeFrame({ payload: new Uint8Array(1024 * 1024), timestamp: Timestamp.fromMillis(1000) });
	group.finishAt(1400n);
	hooks.skipTrackGroups(copy, 1001n, 1400n);
	hooks.createEmpty(copy, 2000n).finish();
	copy.close();
	await yieldNow();

	consumer.track("video").subscribe({ ranges: [{ start: 1200n, end: 1200n }] });
	expect((await pendingRequest(consumer))?.name).toBe("video");
});

test("a staged track resolves its subscribers at commit, with what was written", async () => {
	const consumer = new TestConsumer();
	const track = consumer.track("video");
	const reader = track.subscribe().ordered();
	const request = await pendingRequest(consumer);
	if (!request) throw new Error("expected request");

	const staged = hooks.stageRequest(request, { timescale: Timescale.MILLI });
	// The staged track has no timescale until commit, so the group is created at its key.
	const group = hooks.createEmpty(staged.producer, 0n);
	group.writeFrame(textFrame("hello", Timestamp.fromMillis(0)));
	group.finish();
	const pending = Symbol("pending");
	expect(await Promise.race([track.info(), Promise.resolve(pending)])).toBe(pending);

	staged.commit();
	expect((await track.info()).timescale).toBe(Timescale.MILLI);
	expect(await reader.readFrame().then(frameText)).toBe("hello");
});

// A broadcast keeps nothing of a name once its track is gone: a replacement numbers and times its
// groups from scratch, and the application owns keeping them past its predecessor's.
test("a replacement producer starts over", async () => {
	const broadcast = new BroadcastProducer();

	// Pull before subscribing: a broadcast nobody serves on demand answers NotFound instead.
	const firstPull = wireOf(broadcast).requested();
	const firstSubscriber = broadcast.track("media").subscribe();
	const firstRequest = await firstPull;
	if (!firstRequest) throw new Error("expected first request");
	const first = firstRequest.accept({ timescale: Timescale.MILLI });
	const group = hooks.createEmpty(first, 8n);
	group.writeFrame(textFrame("a", Timestamp.fromMillis(1000)));
	group.finish();
	firstSubscriber.close();
	first.finish();
	first.close();

	const secondSubscriber = broadcast.track("media").subscribe();
	const secondRequest = await wireOf(broadcast).requested();
	if (!secondRequest) throw new Error("expected second request");
	const second = secondRequest.accept({ timescale: Timescale.MILLI });
	const appended = hooks.appendNext(second);
	expect(appended.start).toBe(0n);
	appended.writeFrame(textFrame("b", Timestamp.fromMillis(500)));
	secondSubscriber.close();
	second.finish();
	second.close();

	broadcast.removeTrack("media");
	const third = defined(broadcast.createTrack("media", { timescale: Timescale.MILLI }));
	third.finishAt({ group: 0n, frame: 0 });
	third.close();
	broadcast.close();
});

test("createTrack answers a queued request", async () => {
	const broadcast = new BroadcastProducer();
	const pulled = wireOf(broadcast).requested();
	const info = broadcast.track("media").info();
	const subscriber = broadcast.track("media").subscribe().ordered();

	// The track is created before any handler takes the queued request.
	const producer = defined(broadcast.createTrack("media", { timescale: Timescale.MILLI, priority: 3 }));
	producer.writeFrame(textFrame("hello", Timestamp.fromMillis(1)));
	expect(await subscriber.readFrame().then(frameText)).toBe("hello");
	expect((await info).priority).toBe(3);

	// No handler ever sees the request, and the lookup that opened it leaves the track open.
	expect(await pendingRequest(broadcast)).toBeUndefined();
	subscriber.close();
	await unwanted(producer.demand());
	expect(producer.closed.peek()).toBeUndefined();

	// Later subscriptions read the created track, and the name stays taken.
	const again = broadcast.track("media").subscribe().ordered();
	producer.writeFrame(textFrame("again", Timestamp.fromMillis(2)));
	expect(await again.readFrame().then(frameText)).toBe("again");
	expect(broadcast.createTrack("media")).toBeUndefined();

	broadcast.close();
	expect(await pulled).toBeUndefined();
});

test("createTrack with invalid info rejects the queued request it answers", async () => {
	const broadcast = new BroadcastProducer();
	const pulled = wireOf(broadcast).requested();
	const subscriber = broadcast.track("media").subscribe();

	expect(() => broadcast.createTrack("media", { priority: 256 })).toThrow();
	expect(await subscriber.closed).toBeInstanceOf(Error);

	// The refused request no longer holds the name.
	defined(broadcast.createTrack("media"));
	broadcast.close();
	expect(await pulled).toBeUndefined();
});

test("createTrack does not take over a request a handler already pulled", async () => {
	const broadcast = new BroadcastProducer();
	const pulled = wireOf(broadcast).requested();
	broadcast.track("media").subscribe();
	const request = await pulled;
	if (!request) throw new Error("expected request");

	// The handler holds it, so the name stays duplicate until it answers, as in Rust.
	expect(broadcast.createTrack("media")).toBeUndefined();
	request.reject(new Error("request refused"));
	broadcast.close();
});

test("publishing-side subscriptions coalesce onto one request", async () => {
	const broadcast = new BroadcastProducer();
	const pulled = wireOf(broadcast).requested();
	const info = broadcast.track("media").info();
	const a = broadcast.track("media").subscribe().ordered();
	const b = broadcast.track("media").subscribe().ordered();

	// One request serves the info lookup and every subscriber.
	const request = await pulled;
	expect(request?.name).toBe("media");
	expect(await pendingRequest(broadcast)).toBeUndefined();

	if (!request) throw new Error("expected request");
	const producer = request.accept({ timescale: Timescale.MILLI });
	producer.writeFrame(textFrame("hello"));
	expect(await a.readFrame().then(frameText)).toBe("hello");
	expect(await b.readFrame().then(frameText)).toBe("hello");
	await info;
	// The lookup leaves the shared producer to its subscribers.
	expect(producer.closed.peek()).toBeUndefined();
	a.close();
	b.close();
	await unwanted(producer.demand());
	expect(producer.closed.peek()).toBeUndefined();

	producer.finish();
	producer.close();
	broadcast.close();
});

test("an info lookup joining a subscription's request is answered after the subscriber leaves", async () => {
	const broadcast = new BroadcastProducer();
	const pulled = wireOf(broadcast).requested();
	const subscriber = broadcast.track("media").subscribe();
	const info = broadcast.track("media").info();
	const request = await pulled;
	if (!request) throw new Error("expected request");

	// Flush every pending notification, so only the lookup is left holding demand.
	subscriber.close();
	await yieldNow();
	expect(request.demand().wanted.peek()).toBe(true);
	expect(hooks.demandSubscribed(request.demand())).toBe(false);

	request.accept({ timescale: Timescale.MILLI, priority: 2 });
	expect((await info)?.priority).toBe(2);
	broadcast.close();
});

test("an info lookup releases a request nobody subscribed to", async () => {
	const broadcast = new BroadcastProducer();
	const pulled = wireOf(broadcast).requested();
	const info = broadcast.track("media").info();
	const request = await pulled;
	if (!request) throw new Error("expected request");
	const producer = request.accept();
	await info;
	expect(producer.closed.peek()).toBeDefined();

	// The next subscription asks again.
	const subscriber = broadcast.track("media").subscribe();
	expect((await pendingRequest(broadcast))?.name).toBe("media");
	subscriber.close();
	broadcast.close();
});

test("held info lookups keep a request until the last one lets go", async () => {
	const broadcast = new BroadcastProducer();
	const pulled = wireOf(broadcast).requested();
	const first = new AbortController();
	const opened = wireOf(broadcast).resolveTrackInfo("media", first.signal);
	const request = await pulled;
	if (!request) throw new Error("expected request");
	expect(request.demand().wanted.peek()).toBe(true);
	const producer = request.accept();
	const second = new AbortController();
	await wireOf(broadcast).resolveTrackInfo("media", second.signal);
	await opened;

	// The lookup that opened the request lets go first, under the one still holding it.
	first.abort();
	expect(producer.closed.peek()).toBeUndefined();
	// An answered lookup still held is the accepted track's demand, as a subscriber is.
	expect(producer.demand().wanted.peek()).toBe(true);

	second.abort();
	expect(producer.demand().wanted.peek()).toBe(false);
	expect(producer.closed.peek()).toBeDefined();
	broadcast.close();
});

test("a held info lookup stops counting as demand once its track closes", async () => {
	const broadcast = new BroadcastProducer();
	const pulled = wireOf(broadcast).requested();
	const first = new AbortController();
	const opened = wireOf(broadcast).resolveTrackInfo("media", first.signal);
	const request = await pulled;
	if (!request) throw new Error("expected request");
	const producer = request.accept({ timescale: Timescale.MILLI });
	const second = new AbortController();
	await wireOf(broadcast).resolveTrackInfo("media", second.signal);
	await opened;
	expect(producer.demand().wanted.peek()).toBe(true);

	producer.close();
	expect(producer.demand().wanted.peek()).toBe(false);
	// A hold letting go after the close reports demand again, which stays off.
	first.abort();
	expect(producer.demand().wanted.peek()).toBe(false);
	second.abort();
	broadcast.close();
});

test("an abandoned info lookup's request goes once answered", async () => {
	const broadcast = new BroadcastProducer();
	const pulled = wireOf(broadcast).requested();
	const hold = new AbortController();
	const info = wireOf(broadcast).resolveTrackInfo("media", hold.signal);
	const request = await pulled;
	if (!request) throw new Error("expected request");

	hold.abort();
	await expect(info).rejects.toThrow();

	// The handler still gets an open track, and the answer lets it go.
	const producer = request.accept({ timescale: Timescale.MILLI });
	producer.writeFrame(textFrame("late"));
	await producer.closed;
	broadcast.close();
});

test("a held info lookup on an inserted track leaves it open when it lets go", async () => {
	const broadcast = new BroadcastProducer();
	const track = defined(broadcast.createTrack("media", { timescale: Timescale.MILLI }));
	const hold = new AbortController();
	await wireOf(broadcast).resolveTrackInfo("media", hold.signal);

	hold.abort();
	expect(track.closed.peek()).toBeUndefined();
	broadcast.close();
});

test("removeTrack leaves a track that only a request serves", async () => {
	const broadcast = new BroadcastProducer();
	const pulled = wireOf(broadcast).requested();
	const subscriber = broadcast.track("media").subscribe();
	const request = await pulled;
	if (!request) throw new Error("expected request");
	const producer = request.accept();

	broadcast.removeTrack("media");
	expect(producer.closed.peek()).toBeUndefined();

	subscriber.close();
	producer.finish();
	producer.close();
	broadcast.close();
});

test("closing a broadcast rejects a dequeued request", async () => {
	const broadcast = new BroadcastProducer();
	const pulled = wireOf(broadcast).requested();
	const subscriber = broadcast.track("media").subscribe();
	const request = await pulled;
	if (!request) throw new Error("expected request");
	broadcast.close();
	await expect(subscriber.info()).rejects.toMatchObject({ code: StreamCode.Internal });

	const producer = request.accept({ timescale: Timescale.MILLI });
	expect(() => hooks.appendNext(producer)).toThrow("track is closed");
	await expect(subscriber.info()).rejects.toMatchObject({ code: StreamCode.Internal });
	subscriber.close();
	producer.finish();
	producer.close();
});

test("a request exposes the aggregate subscription options", async () => {
	const consumer = new TestConsumer();

	consumer.track("video").subscribe(
		withMax({
			priority: 3,
			delay: { max: Duration.millis(100) },
			ranges: [{ start: 10n, end: 19n }],
		}),
	);
	consumer.track("video").subscribe(
		withMax({
			priority: 7,
			delay: { max: Duration.millis(250) },
			ranges: [{ start: 0n, end: 29n }],
		}),
	);

	const request = await pendingRequest(consumer);
	expect(request?.subscription).toEqual(
		withMax({
			priority: 7,
			delay: { max: Duration.millis(250) },
			order: "descending",
			ranges: [{ start: 0n, end: 29n }],
		}),
	);
	expect(request?.priority).toBe(7);
});

test("requested selects the highest current priority", async () => {
	const consumer = new TestConsumer();

	const first = consumer.track("first").subscribe(everyRange({}, { priority: 1 }));
	consumer.track("second").subscribe(everyRange({}, { priority: 5 }));
	const updated = first.subscription.changed();
	first.update(everyRange({}, { priority: 9 }));
	await updated;

	expect((await wireOf(consumer).requested())?.name).toBe("first");
	expect((await wireOf(consumer).requested())?.name).toBe("second");
});

test("a consumer clone shares the broadcast until every handle closes", () => {
	const consumer = new TestConsumer();
	const clone = consumer.clone();

	// Closing one handle leaves the shared broadcast live for the other...
	consumer.close();
	expect(consumer.closed.peek()).toBeUndefined();
	expect(clone.closed.peek()).toBeUndefined();

	// ...and closing the last handle closes it for both.
	clone.close();
	expect(consumer.closed.peek()).toBeDefined();
	expect(clone.closed.peek()).toBeDefined();
});

test("closing every consumer leaves a produced broadcast to its producer", async () => {
	const producer = new BroadcastProducer();
	const track = defined(producer.createTrack("video"));
	const consumer = producer.consume();
	const subscriber = consumer.track("video").subscribe();
	consumer.close();
	subscriber.close();
	expect(producer.closed.peek()).toBeUndefined();

	track.close();
	producer.close();
	expect(producer.closed.peek()).toBeNull();
});

test("double-closing a consumer handle does not prematurely close the broadcast", () => {
	const consumer = new TestConsumer();
	const clone = consumer.clone();

	// The double close must decrement the shared count only once...
	clone.close();
	clone.close();
	expect(consumer.closed.peek()).toBeUndefined();

	// ...so the broadcast still stays live until the other handle closes.
	consumer.close();
	expect(consumer.closed.peek()).toBeDefined();
});

test("consumer track subscriptions fan out and close independently", async () => {
	const consumer = new TestConsumer();

	// Two subscriptions to one track dedupe onto a single upstream request...
	const a = consumer.track("video").subscribe().ordered();
	const b = consumer.track("video").subscribe().ordered();

	const request = await pendingRequest(consumer);
	if (!request) throw new Error("expected request");
	expect(await pendingRequest(consumer)).toBeUndefined();

	const producer = request.accept({ timescale: Timescale.MILLI });
	producer.writeFrame(textFrame("one", Timestamp.fromMillis(1)));
	expect(await a.readFrame().then(frameText)).toBe("one");
	expect(await b.readFrame().then(frameText)).toBe("one");

	// ...and closing one subscriber leaves the other (and the shared upstream) delivering.
	a.close();
	producer.writeFrame(textFrame("two", Timestamp.fromMillis(2)));
	expect(await b.readFrame().then(frameText)).toBe("two");
});

test("subscribe serves a statically inserted track without a request", async () => {
	const broadcast = new BroadcastProducer();

	const track1 = defined(broadcast.createTrack("track1", { timescale: Timescale.MILLI }));
	hooks.appendNext(track1).finish();

	// The track already exists, so subscribe resolves immediately (no requested()).
	const sub1 = broadcast.track("track1").subscribe().ordered();
	expect((await sub1.nextGroup())?.start).toBe(0n);

	// No on-demand request was emitted for it.
	expect(await pendingRequest(broadcast)).toBeUndefined();

	// A second static track behaves the same.
	const track2 = defined(broadcast.createTrack("track2", { timescale: Timescale.MILLI }));

	const sub2 = broadcast.track("track2").subscribe().ordered();
	hooks.appendNext(track2).finish();
	expect((await sub2.nextGroup())?.start).toBe(0n);
});

test("two subscribers to one inserted track each get a full copy", async () => {
	const broadcast = new BroadcastProducer();
	const producer = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));

	const a = broadcast
		.track("video")
		.subscribe(withMax({ delay: { max: Duration.millis(5000) } }))
		.ordered();
	const b = broadcast
		.track("video")
		.subscribe(withMax({ delay: { max: Duration.millis(5000) } }))
		.ordered();

	producer.writeFrame(textFrame("hello", Timestamp.fromMillis(1)));
	producer.writeFrame(textFrame("world", Timestamp.fromMillis(2)));

	// Neither subscriber steals from the other: both see every frame in order.
	expect(await a.readFrame().then(frameText)).toBe("hello");
	expect(await b.readFrame().then(frameText)).toBe("hello");
	expect(await a.readFrame().then(frameText)).toBe("world");
	expect(await b.readFrame().then(frameText)).toBe("world");
});

test("a late subscriber replays the cached window", async () => {
	const broadcast = new BroadcastProducer();
	const producer = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));

	// Written before anyone subscribes; retained in the cache for replay.
	producer.writeFrame(textFrame("early", Timestamp.fromMillis(1)));

	const late = broadcast.track("video").subscribe().ordered();
	expect(await late.readFrame().then(frameText)).toBe("early");

	producer.writeFrame(textFrame("later", Timestamp.fromMillis(2)));
	expect(await late.readFrame().then(frameText)).toBe("later");
});

test("a read skips a group whose front was shed, as it does any failed group", async () => {
	const broadcast = new BroadcastProducer();
	const producer = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	const sub = broadcast
		.track("video")
		.subscribe(withMax({ delay: { max: Duration.millis(5000) } }))
		.ordered();

	// Group 0 sheds its front without aborting the writer.
	const g0 = hooks.appendNext(producer);
	for (let i = 0; i < 40; i++)
		g0.writeFrame({ payload: new Uint8Array(1024 * 1024), timestamp: Timestamp.fromMillis(0) });

	// Group 1 is clean.
	const g1 = hooks.appendNext(producer);
	g1.writeFrame({ payload: new TextEncoder().encode("ok"), timestamp: Timestamp.fromMillis(1) });
	g1.finish();

	// The reader hits the shed front in group 0, a gap it reads past to group 1.
	expect(await sub.readFrame().then(frameText)).toBe("ok");
});

test("a stalled consumer does not pin evicted groups", async () => {
	const clock = manual();
	try {
		clock.jump(Duration.millis(10_000));

		const broadcast = new BroadcastProducer();
		const producer = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));

		// A subscriber that never reads. Its sink must not grow without bound. No max delay,
		// so only eviction (not a skip of a superseded group) can drop the old group.
		const stalled = broadcast.track("video").subscribe(withMax({ delay: { max: null } }));

		producer.writeFrame(textFrame("old"));

		// Advance past the cache window and write again, which scans for idle groups. The old
		// (closed, aged-out) group is dropped from the stalled sink, not retained.
		clock.jump(Duration.millis(30_000 + 1_000));
		producer.writeFrame(textFrame("fresh"));

		// The next group in arrival order is the fresh one (starting at 41s): the old (10s) group
		// was evicted, not still buffered ahead of it.
		expect((await stalled.recvGroup())?.start).toBe(41_000n);

		// Nothing else is buffered: a second recvGroup stays pending (the track is open),
		// proving exactly one group remained in the sink rather than two.
		const pending = Symbol("pending");
		const next = await Promise.race([stalled.recvGroup(), Promise.resolve(pending)]);
		expect(next).toBe(pending);
	} finally {
	}
});

test("createTrack commits info up front", async () => {
	const broadcast = new BroadcastProducer();

	const producer = defined(
		broadcast.createTrack("video", {
			timescale: Timescale.MILLI,
			maxAge: Duration.millis(2000),
			priority: 3,
		}),
	);
	expect(producer.name).toBe("video");

	const info = await broadcast.track("video").info();
	expect(info.maxAge).toEqual(Duration.millis(2000));
	expect(info.priority).toBe(3);
});

test("createTrack returns undefined for a duplicate live name", () => {
	const broadcast = new BroadcastProducer();
	defined(broadcast.createTrack("dup", { timescale: Timescale.MILLI }));
	expect(broadcast.createTrack("dup", { timescale: Timescale.MILLI })).toBeUndefined();
});

test("a finished track is still served from its cache", async () => {
	const broadcast = new BroadcastProducer();
	const track = defined(broadcast.createTrack("track1", { timescale: Timescale.MILLI }));
	track.writeFrame(textFrame("last"));
	track.finish();
	track.close();

	// Like Rust, finishing keeps the track: a late subscriber reads the cache, then the clean end.
	const late = broadcast
		.consume()
		.track("track1")
		.subscribe(withMax({ delay: { max: Duration.millis(5000) } }))
		.ordered();
	expect(await late.readFrame().then(frameText)).toBe("last");
	expect(await late.nextGroup()).toBeUndefined();
	expect(await broadcast.track("track1").info()).toBeDefined();
	expect(await pendingRequest(broadcast)).toBeUndefined();
});

test("an unfinished track becomes unroutable when its broadcast closes first", async () => {
	const broadcast = new BroadcastProducer();
	const track = defined(broadcast.createTrack("video"));
	const reader = broadcast.track("video").subscribe();

	broadcast.close();
	track.close();
	await expect(reader.recvGroup()).rejects.toMatchObject({ code: StreamCode.Unroutable });
});

test("an unfinished track drops readers while its broadcast is open", async () => {
	const broadcast = new BroadcastProducer();
	const track = defined(broadcast.createTrack("video"));
	const reader = broadcast.track("video").subscribe();

	track.close();
	await expect(reader.recvGroup()).rejects.toBeInstanceOf(Dropped);
});

test("a finished track drains after its broadcast closes", async () => {
	const broadcast = new BroadcastProducer();
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	const reader = broadcast.track("video").subscribe().ordered();
	track.writeFrame(textFrame("last"));
	track.finish();

	broadcast.close();
	track.close();
	expect(await reader.readFrame().then(frameText)).toBe("last");
	expect(await reader.nextGroup()).toBeUndefined();
});

test("a closed track is gone, so a subscribe with no handler answers NotFound", async () => {
	const broadcast = new BroadcastProducer();
	defined(broadcast.createTrack("track1")).close();

	// Nothing serves requests on demand, so this must fail rather than wait forever.
	const subscriber = broadcast.consume().track("track1").subscribe();
	await expect(subscriber.info()).rejects.toBeInstanceOf(NotFound);
	await expect(subscriber.recvGroup()).rejects.toBeInstanceOf(NotFound);
	await expect(broadcast.track("track1").info()).rejects.toBeInstanceOf(NotFound);
});

// The route went away rather than judging the track, so a reader asks the next one.
test("a closed broadcast answers every lookup Unroutable", async () => {
	const unroutable = expect.objectContaining({ code: StreamCode.Unroutable });
	const broadcast = new BroadcastProducer();
	const wire = wireOf(broadcast.consume());
	broadcast.close();
	expect(() => wire.subscribe("track1")).toThrow(unroutable);
	expect(() => wire.datagrams("track1")).toThrow(unroutable);
	await expect(wire.resolveTrackInfo("track1")).rejects.toEqual(unroutable);

	const front = new Front();
	front.consumer.close();
	expect(() => wireOf(front.consumer).subscribe("track1")).toThrow(unroutable);
});

test("a closed track falls through to a request when a handler is serving", async () => {
	const broadcast = new BroadcastProducer();
	const pulled = wireOf(broadcast).requested();
	defined(broadcast.createTrack("track1")).close();

	broadcast.track("track1").subscribe();
	expect((await pulled)?.name).toBe("track1");
});

test("a track released unfinished stays readable below its cut while it holds a group", async () => {
	const broadcast = new BroadcastProducer();
	const track = defined(broadcast.createTrack("video", { maxAge: null }));
	for (const key of [0n, 1n]) hooks.createEmpty(track, key).finish();
	track.close();

	expect((await wireOf(broadcast).fetchGroup("video", 0n)).start).toBe(0n);
	await expect(wireOf(broadcast).fetchGroup("video", 2n)).rejects.toBeInstanceOf(NotFound);
	// Without its history served, a live subscription drains what the track holds before ending as
	// it was left, while one past every group it holds finds nothing.
	const live = broadcast.track("video").subscribe();
	expect((await live.recvGroup())?.start).toBe(1n);
	await expect(live.recvGroup()).rejects.toBeInstanceOf(Dropped);
	const past = broadcast.track("video").subscribe({ ranges: [{ start: 2n }] });
	await expect(past.recvGroup()).rejects.toBeInstanceOf(NotFound);
});

test("a late time start inside a released track's newest finished span drains that group", async () => {
	const broadcast = new BroadcastProducer();
	const track = defined(broadcast.createTrack("video", { maxAge: null }));
	hooks.createEmpty(track, 1000n).finishAt(1400n);
	track.close();

	// The group's end proves it spans every time up to 1400, so a read from 1200 drains it. One from
	// that end, as a relay resuming past the cut asks, still finds nothing, and so does one placed at a
	// key inside the span, as a subscriber recovering skipped keys before lite-07 asks, which reads
	// from that key on.
	const inside = broadcast.track("video").subscribe({ ranges: [{ start: 1200n }] });
	expect((await inside.recvGroup())?.start).toBe(1000n);
	await expect(inside.recvGroup()).rejects.toBeInstanceOf(Dropped);
	const past = broadcast.track("video").subscribe({ ranges: [{ start: 1400n }] });
	await expect(past.recvGroup()).rejects.toBeInstanceOf(NotFound);
	const placed = broadcast.track("video").subscribe({ ranges: [{ start: 1200n }], placed: new Map([[0, 1200n]]) });
	await expect(placed.recvGroup()).rejects.toBeInstanceOf(NotFound);
});

test("a released track's history ends a read bounded below its cut cleanly, and a live one past it", async () => {
	const broadcast = new BroadcastProducer();
	const track = defined(broadcast.createTrack("video", { maxAge: null }));
	const requests = track.requests();
	for (const key of [0n, 1n]) hooks.createEmpty(track, key).finish();
	track.close();

	const bounded = broadcast.track("video").subscribe({ ranges: [{ start: 0n, end: 1n, order: "ascending" }] });
	const starts: bigint[] = [];
	for (let group = await bounded.recvGroup(); group; group = await bounded.recvGroup()) starts.push(group.start);
	expect(starts).toEqual([0n, 1n]);

	const live = broadcast.track("video").subscribe();
	expect((await live.recvGroup())?.start).toBe(1n);
	await expect(live.recvGroup()).rejects.toBeInstanceOf(Dropped);
	requests.close();
});

test("a reader waiting when its track is released wakes for the cut while the handler still serves the history", async () => {
	const broadcast = new BroadcastProducer();
	const track = defined(broadcast.createTrack("video", { maxAge: null }));
	const requests = track.requests();
	hooks.createEmpty(track, 0n).finish();
	const live = broadcast.track("video").subscribe();
	expect((await live.recvGroup())?.start).toBe(0n);
	expect((await live.largest())?.group).toBe(0n);
	const parked = live.recvGroup();
	const finished = live.finished();
	const largest = live.largest();
	track.close();
	const [parkedEnd, finishedEnd, largestEnd] = await Promise.allSettled([parked, finished, largest]);
	expect(parkedEnd).toMatchObject({ status: "rejected", reason: expect.any(Dropped) });
	expect(finishedEnd).toMatchObject({ status: "rejected", reason: expect.any(Dropped) });
	expect(largestEnd).toEqual({ status: "fulfilled", value: undefined });
	requests.close();
	broadcast.close();
});

test("a release ends a reader bounded below its cut cleanly, joined before it or after", async () => {
	for (const late of [false, true]) {
		const broadcast = new BroadcastProducer();
		const track = defined(broadcast.createTrack("video", { maxAge: null }));
		for (const key of [0n, 1n]) hooks.createEmpty(track, key).finish();
		const bounded = { ranges: [{ start: 0n, end: 1n, order: "ascending" as const }] };
		const early = late ? undefined : broadcast.track("video").subscribe(bounded);
		track.close();
		const reader = early ?? broadcast.track("video").subscribe(bounded);
		const starts: bigint[] = [];
		for (let group = await reader.recvGroup(); group; group = await reader.recvGroup()) starts.push(group.start);
		expect(starts).toEqual([0n, 1n]);
		broadcast.close();
	}
});

test("a subscription naming no ranges joins live, so a released track's name goes to the handler", async () => {
	const broadcast = new BroadcastProducer();
	const pulled = wireOf(broadcast).requested();
	const track = defined(broadcast.createTrack("video", { maxAge: null }));
	hooks.createEmpty(track, 0n).finish();
	track.close();
	broadcast.track("video").subscribe({});
	expect((await pulled)?.name).toBe("video");
	broadcast.close();
});

test("a released track is let go once the pool reclaims its last group, not only at its next lookup", async () => {
	const clock = manual();
	try {
		const broadcast = new BroadcastProducer();
		const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
		hooks.poolTrack(track, new cache.Pool({ expiry: Duration.millis(1_000) }));
		hooks.appendNext(track).finish();
		track.close();
		let unkept = false;
		hooks.onUnkept(track, () => {
			unkept = true;
		});
		expect(unkept).toBe(false);
		await clock.advance(Duration.millis(1_500));
		expect(unkept).toBe(true);
		broadcast.close();
	} finally {
	}
});

// A broadcast's close that counts the callbacks still waiting on it.
class Watched extends Once<null> {
	watching = 0;

	override changed(): Promise<null | undefined>;
	override changed(fn: (value: null | undefined) => void): Dispose;
	override changed(fn?: (value: null | undefined) => void): Promise<null | undefined> | Dispose {
		if (!fn) return super.changed();
		this.watching++;
		const dispose = super.changed(fn);
		return () => {
			this.watching--;
			dispose();
		};
	}
}

test("a history ending before its broadcast closes stops watching that broadcast", async () => {
	const home = new Watched();
	const track = new TrackProducer("video", { maxAge: null });
	hooks.homeTrack(track, home);
	const requests = track.requests();
	track.close();
	expect(home.watching).toBe(1);
	requests.close();
	expect(home.watching).toBe(0);
	home.set(null);
});

test("a live read of a released track asks the handler anew, while a bounded one reads what was kept", async () => {
	const broadcast = new BroadcastProducer();
	const pulled = wireOf(broadcast).requested();
	const track = defined(broadcast.createTrack("video", { maxAge: null }));
	const requests = track.requests();
	hooks.createEmpty(track, 0n).finish();
	track.close();

	const bounded = broadcast.track("video").subscribe({ ranges: [{ start: 0n, end: 0n }] });
	expect((await bounded.recvGroup())?.start).toBe(0n);
	expect(await bounded.recvGroup()).toBeUndefined();
	expect(await Promise.race([pulled, yieldNow().then(() => "none")])).toBe("none");

	broadcast.track("video").subscribe();
	expect((await pulled)?.name).toBe("video");
	requests.close();
});

// A live join a relay already placed names the groups it reads, so one ending below where a released track
// was cut is answered from what was kept, and ends cleanly, rather than asking the handler for the track anew.
// Mirrors the Rust `a_placed_join_below_a_kept_track_s_end_ends_cleanly`.
test("a placed join below a released track's cut reads what was kept", async () => {
	const broadcast = new BroadcastProducer();
	const pulled = wireOf(broadcast).requested();
	const track = defined(broadcast.createTrack("video", { maxAge: null }));
	const requests = track.requests();
	for (const key of [0n, 8n]) hooks.createEmpty(track, key).finish();
	track.close();

	const live = { live: { min: null, max: Duration.ZERO } };
	const read = broadcast.track("video").subscribe({
		ranges: [{ start: live, end: 8n }],
		placed: new Map([[0, 8n]]),
	});
	expect(await Promise.race([pulled, yieldNow().then(() => "none")])).toBe("none");
	expect((await read.recvGroup())?.start).toBe(8n);
	expect(await read.recvGroup()).toBeUndefined();
	requests.close();
	broadcast.close();
});

test("creating a track replaces one kept for its history", async () => {
	const broadcast = new BroadcastProducer();
	const track = defined(broadcast.createTrack("video", { maxAge: null }));
	const requests = track.requests();
	hooks.createEmpty(track, 0n).finish();
	track.close();

	const next = defined(broadcast.createTrack("video", { maxAge: null }));
	hooks.createEmpty(next, 5n).finish();
	expect((await broadcast.track("video").subscribe().recvGroup())?.start).toBe(5n);
	requests.close();
});

test("a released track stays listed while its history is served", async () => {
	const broadcast = new BroadcastProducer();
	const track = defined(broadcast.createTrack("video"));
	const requests = track.requests();
	const tracks = broadcast.consume().tracks();
	expect((await tracks.next())?.kind).toBe("added");
	expect((await tracks.next())?.kind).toBe("synced");
	track.close();
	const next = tracks.next();
	expect(await Promise.race([next, yieldNow().then(() => "none")])).toBe("none");
	requests.close();
	expect((await next)?.kind).toBe("removed");
});

test("a finished track keeps reporting its newest group once closed, and one released unfinished none", () => {
	const broadcast = new BroadcastProducer();
	const finished = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	finished.appendGroup(textFrame("a", Timestamp.fromMillis(5))).finish();
	finished.finish();
	finished.close();
	expect(wireOf(broadcast).largest("video")?.groupId).toBe(5n);

	const cut = defined(broadcast.createTrack("audio", { timescale: Timescale.MILLI, maxAge: null }));
	cut.appendGroup(textFrame("a", Timestamp.fromMillis(5))).finish();
	cut.close();
	expect(wireOf(broadcast).largest("audio")).toBeUndefined();
	broadcast.close();
});

test("a fetch past where a release cut its track ends at the release, and its handler wants it no more", async () => {
	for (const taken of [false, true]) {
		const broadcast = new BroadcastProducer();
		const track = defined(broadcast.createTrack("video", { maxAge: null }));
		const requests = track.requests();
		for (let key = 0n; key <= 10n; key++) hooks.createEmpty(track, key).finish();
		const fetched = wireOf(broadcast)
			.fetchGroup("video", 15n)
			.catch((err: unknown) => err);
		const fill = taken ? defined(await requests.requestedFill()) : undefined;
		track.close();
		// The group can never exist, as a fetch made after the release finds.
		expect(await Promise.race([fetched, yieldNow().then(() => "pending")])).toMatchObject({
			code: StreamCode.NotFound,
		});
		if (fill) expect(fill.wanted()).toBeUndefined();
		else expect(await Promise.race([requests.requestedFill(), yieldNow().then(() => "none")])).toBe("none");
		fill?.close();
		requests.close();
		broadcast.close();
	}
});

test("a released track's readers see it closed while its history is still served", async () => {
	const broadcast = new BroadcastProducer();
	const track = defined(broadcast.createTrack("video", { maxAge: null }));
	const requests = track.requests();
	hooks.createEmpty(track, 0n).finish();
	const live = broadcast.track("video").subscribe();
	const ordered = broadcast.track("video").subscribe().ordered();
	track.close();
	const late = broadcast.track("video").subscribe();
	const bounded = broadcast.track("video").subscribe({ ranges: [{ start: 0n, end: 0n }] });
	for (const reader of [live, ordered, late]) expect(reader.closed.peek()).toBeInstanceOf(Dropped);
	expect(bounded.closed.peek()).toBeNull();
	expect(await Promise.race([ordered.nextSkip(), yieldNow().then(() => "pending")])).toBeUndefined();
	// Still open for the history below the cut.
	expect((await bounded.recvGroup())?.start).toBe(0n);
	requests.close();
	broadcast.close();
});

test("a released track's history ends a read capped below its cut cleanly, whatever its ranges", async () => {
	const broadcast = new BroadcastProducer();
	const track = defined(broadcast.createTrack("video", { maxAge: null }));
	const requests = track.requests();
	for (let key = 0n; key <= 10n; key++) hooks.createEmpty(track, key).finish();
	const capped = broadcast
		.track("video")
		.subscribe({ ranges: [{ start: 0n, order: "ascending" }] })
		.withRange({ end: { excluded: 10n } });
	track.close();
	const starts: bigint[] = [];
	for (let group = await capped.recvGroup(); group; group = await capped.recvGroup()) starts.push(group.start);
	expect(starts).toEqual([0n, 1n, 2n, 3n, 4n, 5n, 6n, 7n, 8n, 9n]);
	requests.close();
	broadcast.close();
});

test("removeTrack drops the static entry", async () => {
	// While the static entry exists, subscribing takes the fast path: no on-demand request.
	const kept = new BroadcastProducer();
	defined(kept.createTrack("track1", { timescale: Timescale.MILLI }));
	kept.track("track1").subscribe();
	expect(await pendingRequest(kept)).toBeUndefined();

	// With the entry removed and nothing serving on demand, the track is not found.
	const removed = new BroadcastProducer();
	defined(removed.createTrack("track1", { timescale: Timescale.MILLI }));
	removed.removeTrack("track1");
	await expect(removed.track("track1").subscribe().info()).rejects.toBeInstanceOf(NotFound);
});

test("close rejects a still-pending track request so its subscriber unblocks", async () => {
	const broadcast = new TestConsumer();

	// Subscribing with no static entry queues an on-demand request; the subscriber
	// blocks on info() until that request is answered.
	const subscriber = broadcast.track("video").subscribe();
	const info = subscriber.info();

	// Closing must reject the still-queued request rather than silently dropping it,
	// so the awaiting subscriber rejects instead of hanging on a producer that will
	// never be served.
	broadcast.close();

	await expect(info).rejects.toThrow();
});

// A fetch parks for a group that has yet to be published, which is what the consuming wire
// layer's coalescing relies on. The publisher's fill deliberately does not use this path: it
// wants a group that already exists, and waiting for one that is gone would never return.
test("a fetch of a group still to come asks the request handler, and the write answers it", async () => {
	const broadcast = new BroadcastProducer();
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	// As in Rust, the miss goes to the handler at once; without one it would be NotFound.
	const requests = track.requests();

	const pending = wireOf(broadcast).fetchGroup("video", 1n);

	const first = hooks.appendNext(track);
	first.writeFrame({ payload: new TextEncoder().encode("0"), timestamp: Timestamp.fromMillis(0) });
	first.finish();

	const second = hooks.appendNext(track);
	second.writeFrame({ payload: new TextEncoder().encode("1"), timestamp: Timestamp.fromMillis(1) });
	second.finish();

	const group = await pending;
	expect(group.start).toBe(1n);
	expect(await group.readFrame().then(frameText)).toBe("1");

	requests.close();
	broadcast.close();
});

test("aborting a fetch rejects with the signal's reason", async () => {
	const broadcast = new BroadcastProducer();
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	// A request handler keeps the miss pending until the abort.
	const requests = track.requests();

	const early = new Error("early");
	await expect(wireOf(broadcast).fetchGroup("video", 0n, { signal: AbortSignal.abort(early) })).rejects.toBe(early);

	const controller = new AbortController();
	const pending = wireOf(broadcast).fetchGroup("video", 0n, { signal: controller.signal });
	const late = new Error("late");
	controller.abort(late);
	await expect(pending).rejects.toBe(late);

	requests.close();
	broadcast.close();
});

test("a NotFound rejection answers a lookup as absent, where another rejection fails it", async () => {
	const broadcast = new BroadcastProducer();

	const absent = wireOf(broadcast).requested();
	const missing = wireOf(broadcast).resolveTrackInfo("missing");
	const subscriber = broadcast.consume().track("missing").subscribe();
	defined(await absent).reject(new NotFound("camera offline"));
	expect(await missing).toBeUndefined();
	// A reader still fails with the handler's NotFound, and says why without reading the error.
	await expect(subscriber.info()).rejects.toThrow("camera offline");
	expect(hooks.trackAbsent(subscriber)).toBe(true);

	const rejected = wireOf(broadcast).requested();
	const failing = wireOf(broadcast).resolveTrackInfo("rejected");
	const refused = broadcast.consume().track("rejected").subscribe();
	defined(await rejected).reject(new StreamError(StreamCode.NotSupported));
	await expect(failing).rejects.toBeInstanceOf(StreamError);
	await expect(refused.info()).rejects.toBeInstanceOf(StreamError);
	expect(hooks.trackAbsent(refused)).toBe(false);
	broadcast.close();
});

test("a pending track info query is answered by its request, and closing rejects it", async () => {
	const broadcast = new BroadcastProducer();

	const pending = wireOf(broadcast).requested();
	const info = wireOf(broadcast).resolveTrackInfo("video");

	const request = await pending;
	if (!request) throw new Error("expected request");
	// Nobody subscribes to the queried track itself, but the pending query is its demand.
	expect(request.demand().wanted.peek()).toBe(true);
	expect(hooks.demandSubscribed(request.demand())).toBe(false);
	request.accept({ timescale: Timescale.MILLI, priority: 2 });
	expect((await info)?.priority).toBe(2);

	const rejected = wireOf(broadcast).resolveTrackInfo("audio");
	broadcast.close();
	await expect(rejected).rejects.toThrow();
});

// A failed group's consumer settles `closed` with frames still unread; the fetch keeps its mirror
// registered until the caller lets go, so the pool can still reclaim those frames.
test("a fetch of a failed group leaves its unread frames to the pool's expiry", async () => {
	const clock = manual();
	try {
		const broadcast = new BroadcastProducer();
		const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));
		hooks.poolTrack(track, new cache.Pool({ expiry: Duration.millis(1_000) }));

		const failed = hooks.appendNext(track);
		failed.writeFrame(textFrame("unread"));
		const group = await wireOf(broadcast).fetchGroup("video", 0n);
		// The publisher cuts the live group before the caller reads it.
		hooks.abortGroup(failed, new Error("cut"));
		await yieldNow();
		expect(group.closed.peek()).toBeInstanceOf(Error);

		// The idle window reclaims the failed group, which the caller has not read.
		await clock.advance(Duration.millis(1_500));
		await expect(group.readFrame()).rejects.toMatchObject({ code: StreamCode.Evicted });
		broadcast.close();
	} finally {
	}
});

test("a fetch's frame limit ends its reads, leaving the cached group whole", async () => {
	const broadcast = new BroadcastProducer();
	const track = defined(broadcast.createTrack("video"));
	const group = hooks.appendNext(track);
	for (const text of ["a", "b", "c"]) group.writeFrame(textFrame(text, Timestamp.unscaled(0n)));
	const video = broadcast.consume().track("video");
	const read = async (frameLimit?: number) => {
		const fetched = await video.fetchGroup(0n, { frameLimit });
		const texts: (string | undefined)[] = [];
		for (let i = 0; i < (frameLimit ?? 3); i++) texts.push(frameText(defined(await fetched.readFrame())));
		return { fetched, texts };
	};
	// The group is still open, yet a limited read is over once it has its frames.
	const first = await read(1);
	expect(first.texts).toEqual(["a"]);
	expect(first.fetched.done).toBe(true);
	expect(first.fetched.tryReadFrame()).toBeUndefined();
	expect(await first.fetched.readFrame()).toBeUndefined();
	expect(await first.fetched.closed).toBeNull();
	expect((await read(2)).texts).toEqual(["a", "b"]);
	const whole = await read();
	expect(whole.texts).toEqual(["a", "b", "c"]);
	expect(whole.fetched.done).toBe(false);
	group.finish();
	expect(await whole.fetched.readFrame()).toBeUndefined();
	// A limit past the end changes nothing.
	const past = await video.fetchGroup(0n, { frameLimit: 9 });
	for (const text of ["a", "b", "c"]) expect(frameText(defined(await past.readFrame()))).toBe(text);
	expect(await past.readFrame()).toBeUndefined();
	broadcast.close();
});

test("a limited fetch lets go only once its last frame arrived whole", async () => {
	const broadcast = new BroadcastProducer();
	const track = defined(broadcast.createTrack("video"));
	const group = hooks.appendNext(track);
	const frame = group.createFrame({ size: 2, timestamp: Timestamp.unscaled(0n) });
	const fetched = await broadcast.consume().track("video").fetchGroup(0n, { frameLimit: 1 });
	const reading = defined(await fetched.nextFrame());
	expect(await fetched.nextFrame()).toBeUndefined();
	expect(fetched.closed.peek()).toBeUndefined();
	frame.write(new Uint8Array([1, 2]));
	frame.finish();
	expect(await reading.readAll()).toEqual(new Uint8Array([1, 2]));
	expect(await fetched.closed).toBeNull();
	broadcast.close();
});

test.each([0, -1, 1.5, Number.NaN, 2 ** 53])("a fetch refuses a frame limit of %p", async (frameLimit) => {
	const broadcast = new BroadcastProducer();
	broadcast.createTrack("video");
	const video = broadcast.consume().track("video");
	await expect(video.fetchGroup(0n, { frameLimit })).rejects.toBeInstanceOf(RangeError);
	broadcast.close();
});

test("a track name with a lone surrogate is refused where it is named, since UTF-8 would write U+FFFD", () => {
	const broadcast = new BroadcastProducer();
	const consumer = broadcast.consume();
	for (const name of ["\uD800", "a\uDC00", "\uDC00\uD800"]) {
		expect(() => broadcast.createTrack(name)).toThrow("lone surrogate");
		expect(() => broadcast.createDatagrams(name)).toThrow("lone surrogate");
		expect(() => broadcast.track(name)).toThrow("lone surrogate");
		expect(() => consumer.track(name)).toThrow("lone surrogate");
		expect(() => consumer.datagrams(name)).toThrow("lone surrogate");
	}
	// A pair is one scalar, U+10000, and U+FFFD itself is text like any other.
	for (const name of ["𐀀", "a�"]) {
		expect(defined(broadcast.createTrack(name)).name).toBe(name);
		expect(consumer.track(name).name).toBe(name);
	}
	broadcast.close();
});

test("closing the last request handle refuses only unclaimed requests", async () => {
	const broadcast = new BroadcastProducer();
	using first = broadcast.requests();
	using last = broadcast.requests();
	const waiting = first.requestedTrack();
	first.close();
	expect(await waiting).toBeUndefined();
	const subscriber = broadcast.track("first").subscribe();
	const claimed = defined(await last.requestedTrack());
	const queued = broadcast.track("queued").subscribe();
	last.close();
	await expect(queued.info()).rejects.toBeInstanceOf(Dropped);
	await expect(broadcast.track("late").info()).rejects.toBeInstanceOf(NotFound);
	claimed.accept({ priority: 3 });
	expect((await subscriber.info()).priority).toBe(3);
	subscriber.close();
	broadcast.close();
});

test("abandoned requests leave the queue without consuming a pull", async () => {
	const broadcast = new BroadcastProducer();
	using handler = broadcast.requests();
	const subscriber = broadcast.track("cancelled").subscribe();
	subscriber.close();
	const held = new AbortController();
	const lookup = wireOf(broadcast).resolveTrackInfo("lookup", held.signal);
	held.abort();
	await expect(lookup).rejects.toThrow();
	await yieldNow();
	const real = broadcast.track("actual").info();
	const request = defined(await handler.requestedTrack());
	expect(request.name).toBe("actual");
	expect(request.subscription).toBeDefined();
	request.accept();
	await real;
	const pending = handler.requestedTrack();
	handler.close();
	expect(await pending).toBeUndefined();
	broadcast.close();
});

test("a returning reader renews its metadata writer once, keeping completed groups and info", async () => {
	const broadcast = new BroadcastProducer();
	broadcast.serveMeta();
	using handler = broadcast.requests();
	const track = broadcast.consume().meta("video");
	const first = track.subscribe();
	const request = defined(await handler.requestedTrack());
	const writer = request.accept({ timescale: Timescale.MILLI });
	const history = writer.requests();
	history.createHeader({ timestamp: Timestamp.fromMillis(20), size: 4 }).finish();
	history.createHeader({ timestamp: Timestamp.fromMillis(10), size: 2 }).finish();
	first.close();
	await unwanted(writer.demand());
	const next = track.subscribe();
	writer.close();
	const renewal = defined(await handler.requestedTrack());
	expect(renewal.meta).toBeTrue();
	const replacement = renewal.requests();
	const renewed = renewal.accept({ timescale: Timescale.MILLI });
	replacement.createHeader({ timestamp: Timestamp.fromMillis(5), size: 1 }).finish();
	writer.close();
	expect(() => history.createHeader({ timestamp: Timestamp.fromMillis(0), size: 1 })).toThrow();
	expect(() => writer.appendHeader({ timestamp: Timestamp.fromMillis(30), size: 5 })).toThrow();
	expect((await defined(await next.recvGroup()).nextHeader())?.size).toBe(4);
	renewed.appendHeader({ timestamp: Timestamp.fromMillis(30), size: 5 }).finish();
	expect((await defined(await next.recvGroup()).nextHeader())?.size).toBe(5);
	renewed.close();
	await expect(next.recvGroup()).rejects.toBeInstanceOf(Error);
	broadcast.close();
});

test("a pending historical fill passes to a renewing handler", async () => {
	const broadcast = new BroadcastProducer();
	using handler = broadcast.requests();
	const track = broadcast.track("history");
	const viewer = track.subscribe();
	const request = defined(await handler.requestedTrack());
	const initial = request.requests();
	const writer = request.accept({ timescale: Timescale.MILLI, maxAge: null });
	initial.createGroup(textFrame("edge", Timestamp.fromMillis(20))).finish();
	const read = track.fetchGroup(10n);
	await yieldNow();
	writer.close();
	const renewal = defined(await handler.requestedTrack());
	const history = renewal.requests();
	const next = renewal.accept({ timescale: Timescale.MILLI, maxAge: null });
	const fill = defined(await history.requestedFill());
	expect(fill.start).toBe(10n);
	const group = defined(fill.accept(10n));
	group.writeFrame(textFrame("earlier", Timestamp.fromMillis(10)));
	group.finish();
	fill.close();
	expect(frameText(await (await read).readFrame())).toBe("earlier");
	viewer.close();
	next.close();
	broadcast.close();
});

test("a wire failure reaches accepted and staged readers with its original cause", async () => {
	for (const staged of [true, false]) {
		const consumer = new TestConsumer();
		const reader = consumer.track("media").subscribe();
		const request = defined(await wireOf(consumer).requested());
		if (staged) hooks.stageRequest(request, {}).commit();
		else request.accept();
		request.reject(new Error("late public answer"));
		expect(reader.closed.peek()).toBeUndefined();
		const cause = new Error("subscription refused");
		hooks.failRequest(request, cause);
		expect(await reader.closed).toBe(cause);
		consumer.close();
	}
});

const visible = (name: string) => !name.startsWith(".");

test("broadcast demand follows every track, and filtered demand only those it counts", async () => {
	const producer = new BroadcastProducer();
	const status = defined(producer.createTrack(".status"));
	const all = producer.demand();
	const filtered = producer.demandWhere(visible);
	const video = defined(producer.createTrack("video"));
	const heard: [string, boolean][] = [];
	all.wanted.subscribe((wanted) => heard.push(["all", wanted]));
	filtered.wanted.subscribe((wanted) => heard.push(["filtered", wanted]));
	const edge = filtered.wanted.changed();
	expect([all.wanted.peek(), filtered.wanted.peek()]).toEqual([false, false]);

	const readingStatus = status.subscribe();
	expect([all.wanted.peek(), filtered.wanted.peek()]).toEqual([true, false]);
	await yieldNow();
	expect(heard.splice(0)).toEqual([["all", true]]);

	const readingVideo = producer.consume().track("video").subscribe();
	expect(filtered.wanted.peek()).toBe(true);
	expect(await edge).toBe(true);
	await yieldNow();
	expect(heard.splice(0)).toEqual([["filtered", true]]);

	readingVideo.close();
	await yieldNow();
	expect([all.wanted.peek(), filtered.wanted.peek()]).toEqual([true, false]);
	expect(heard.splice(0)).toEqual([["filtered", false]]);

	readingStatus.close();
	await yieldNow();
	expect(all.wanted.peek()).toBe(false);
	expect(heard.splice(0)).toEqual([["all", false]]);

	video.close();
	status.close();
	producer.close();
});

test("a pending request is broadcast demand its filter judges, until its reader leaves", async () => {
	const producer = new BroadcastProducer();
	producer.serveMeta();
	using requests = producer.requests();
	const all = producer.demand();
	const filtered = producer.demandWhere(visible);
	const consumer = producer.consume();

	// Withdrawn before any handler took it.
	const early = consumer.track("video").subscribe();
	expect(filtered.wanted.peek()).toBe(true);
	early.close();
	await yieldNow();
	expect(filtered.wanted.peek()).toBe(false);

	const status = consumer.track(".status").subscribe();
	const headers = consumer.meta(".status").subscribe();
	expect([all.wanted.peek(), filtered.wanted.peek()]).toEqual([true, false]);
	const video = consumer.track("video").subscribe();
	expect(filtered.wanted.peek()).toBe(true);

	for (let i = 0; i < 3; i++) {
		defined(await requests.requestedTrack()).accept();
		expect(filtered.wanted.peek()).toBe(true);
	}
	video.close();
	await yieldNow();
	expect([all.wanted.peek(), filtered.wanted.peek()]).toEqual([true, false]);
	status.close();
	await yieldNow();
	expect(all.wanted.peek()).toBe(true);
	headers.close();
	await yieldNow();
	expect(all.wanted.peek()).toBe(false);
	producer.close();
});

test("a closed track or broadcast is not demand", async () => {
	const producer = new BroadcastProducer();
	const demand = producer.demand();
	const audio = defined(producer.createTrack("audio"));
	audio.subscribe();
	expect(demand.wanted.peek()).toBe(true);
	audio.close();
	expect(demand.wanted.peek()).toBe(false);

	defined(producer.createTrack("video")).subscribe();
	expect(demand.wanted.peek()).toBe(true);
	const edge = demand.wanted.changed();
	producer.close();
	expect(demand.wanted.peek()).toBe(false);
	expect(await edge).toBe(false);
	expect(await demand.closed).toBe(null);
});

const TIMED = { timescale: Timescale.MILLI, maxAge: null };

// A broadcast whose handler serves metadata copies apart, with its handler and what it was asked for.
function separate() {
	const broadcast = new BroadcastProducer();
	broadcast.serveMeta();
	const requests = broadcast.requests();
	return { broadcast, requests, consumer: broadcast.consume() };
}

// The next request once everything queued settled, or undefined when none waits.
async function queued(broadcast: BroadcastProducer): Promise<TrackRequest | undefined> {
	await yieldNow();
	return pendingRequest(broadcast);
}

// Write a group at `at` ms of one frame that many bytes long, so its header names its group.
function writeAt(track: TrackProducer, at: number): void {
	track.appendGroup({ payload: new Uint8Array(at), timestamp: Timestamp.fromMillis(at) }).finish();
}

async function nextSize(reader: MetaSubscriber): Promise<number | undefined> {
	return (await defined(await reader.recvGroup()).nextHeader())?.size;
}

test("a created track shares its payload with metadata readers", async () => {
	const { broadcast, consumer } = separate();
	const track = defined(broadcast.createTrack("video", TIMED));
	writeAt(track, 10);
	const reader = consumer.meta("video").subscribe();
	expect(await nextSize(reader)).toBe(10);
	const lazy = trackMetaOf("video", consumer);
	expect((await lazy.info()).maxAge).toBeNull();
	const group = await lazy.fetchGroup(10n);
	expect(group.start).toBe(10n);
	expect(defined(wireOf(consumer).meta?.())?.largest("video")?.groupId).toBe(10n);
	expect(await queued(broadcast)).toBeUndefined();
	group.close();
	reader.close();
	broadcast.close();
});

test("a created track serves metadata without a handler", async () => {
	const broadcast = new BroadcastProducer();
	broadcast.serveMeta();
	const track = defined(broadcast.createTrack("video", TIMED));
	writeAt(track, 10);
	const consumer = broadcast.consume();
	const reader = consumer.meta("video").subscribe();
	expect(await nextSize(reader)).toBe(10);
	await expect(trackMetaOf("audio", consumer).info()).rejects.toBeInstanceOf(NotFound);
	reader.close();
	// Closed unfinished, it keeps what it holds for them too.
	track.close();
	const late = consumer.meta("video").subscribe();
	expect(await nextSize(late)).toBe(10);
	const lazy = trackMetaOf("video", consumer);
	expect((await lazy.fetchGroup(10n)).start).toBe(10n);
	await expect(lazy.fetchGroup(11n)).rejects.toBeInstanceOf(NotFound);
	late.close();
	broadcast.close();
});

test("a lazy metadata handle follows the track", async () => {
	const { broadcast, consumer, requests } = separate();
	const lazy = consumer.meta("video");
	const track = defined(broadcast.createTrack("video", TIMED));
	writeAt(track, 10);
	const reader = lazy.subscribe();
	expect(await nextSize(reader)).toBe(10);
	reader.close();
	expect(await queued(broadcast)).toBeUndefined();
	track.close();
	const live = lazy.subscribe();
	expect(defined(await requests.requestedTrack()).meta).toBe(true);
	live.close();
	broadcast.close();
});

test.each([false, true])("creating a track takes over queued metadata requests, payload beside: %p", async (beside) => {
	const { broadcast, consumer } = separate();
	const lazy = trackMetaOf("video", consumer);
	const reader = consumer.meta("video").subscribe();
	const info = lazy.info();
	const held = new AbortController();
	const holding = defined(wireOf(consumer).meta?.()).resolveTrackInfo("video", held.signal);
	const fetch = lazy.fetchGroup(10n);
	const gone = lazy.subscribe();
	const payload = beside ? consumer.track("video").subscribe() : undefined;
	gone.close();

	const track = defined(broadcast.createTrack("video", TIMED));
	writeAt(track, 10);
	reader.update({ ranges: [{ priority: 7 }] });
	expect(track.subscription.peek()?.ranges?.some((range) => range.priority === 7)).toBe(true);
	expect((await info).maxAge).toBeNull();
	expect((await holding)?.maxAge).toBeNull();
	const group = await fetch;
	expect(group.start).toBe(10n);
	group.close();
	expect(await nextSize(reader)).toBe(10);
	if (payload) {
		const paid = defined(await payload.recvGroup());
		expect(defined(await paid.readFrame()).payload.byteLength).toBe(10);
		payload.close();
	}
	writeAt(track, 20);
	expect(await nextSize(reader)).toBe(20);
	expect(await queued(broadcast)).toBeUndefined();

	// Its readers are the track's demand, a held lookup included, and leave with it.
	const wanted = track.demand().wanted;
	reader.close();
	await yieldNow();
	expect(wanted.peek()).toBe(true);
	held.abort();
	await yieldNow();
	expect(wanted.peek()).toBe(false);
	expect(broadcast.demand().wanted.peek()).toBe(false);
	broadcast.close();
});

test("a live payload track leaves metadata to its handler", async () => {
	const { broadcast, consumer, requests } = separate();
	const payload = consumer.track("video").subscribe();
	const request = defined(await requests.requestedTrack());
	expect(request.meta).toBe(false);
	request.accept(TIMED);
	const reader = consumer.meta("video").subscribe();
	expect(broadcast.createTrack("video", TIMED)).toBeUndefined();
	const metadata = defined(await requests.requestedTrack());
	expect(metadata.meta).toBe(true);
	metadata
		.accept(TIMED)
		.appendHeader({ timestamp: Timestamp.fromMillis(30), size: 3 })
		.finish();
	expect(await nextSize(reader)).toBe(3);
	reader.close();
	payload.close();
	broadcast.close();
});

test.each([false, true])("creating a track ends a queued metadata renewal, payload beside: %p", async (beside) => {
	const { broadcast, consumer, requests } = separate();
	const reader = consumer.meta("video").subscribe();
	const copy = defined(await requests.requestedTrack()).accept(TIMED);
	copy.appendHeader({ timestamp: Timestamp.fromMillis(5), size: 5 }).finish();
	expect(await nextSize(reader)).toBe(5);
	const payload = beside ? consumer.track("video").subscribe() : undefined;
	copy.close();

	const track = defined(broadcast.createTrack("video", TIMED));
	writeAt(track, 10);
	await expect(reader.recvGroup()).rejects.toBeInstanceOf(Dropped);
	const again = consumer.meta("video").subscribe();
	expect(await nextSize(again)).toBe(10);
	expect(await queued(broadcast)).toBeUndefined();
	again.close();
	payload?.close();
	broadcast.close();
});

test("a live metadata copy is read past what a released created track kept", async () => {
	const { broadcast, consumer, requests } = separate();
	const track = defined(broadcast.createTrack("video", TIMED));
	writeAt(track, 10);
	track.close();
	const lazy = trackMetaOf("video", consumer);
	const reader = lazy.subscribe();
	const copy = defined(await requests.requestedTrack()).accept(TIMED);
	copy.appendHeader({ timestamp: Timestamp.fromMillis(20), size: 20 }).finish();

	const wire = defined(wireOf(consumer).meta?.());
	expect(wire.largest("video")?.groupId).toBe(20n);
	expect(defined(await wire.fetchGroup?.("video", 20n, { cached: true })).start).toBe(20n);
	expect(defined(await wire.fetchGroup?.("video", 10n, { cached: true })).start).toBe(10n);
	reader.close();
	broadcast.close();
});

test("a track created over a payload renewal shares its payload", async () => {
	const { broadcast, consumer, requests } = separate();
	const payload = consumer.track("video").subscribe();
	const served = defined(await requests.requestedTrack()).accept(TIMED);
	await payload.info();
	served.close();

	const track = defined(broadcast.createTrack("video", TIMED));
	writeAt(track, 10);
	const reader = consumer.meta("video").subscribe();
	expect(await nextSize(reader)).toBe(10);
	expect(defined(await payload.recvGroup()).start).toBe(10n);
	expect(await queued(broadcast)).toBeUndefined();
	reader.close();
	payload.close();
	broadcast.close();
});

test("a refused track info rejects the metadata readers waiting on it", async () => {
	const { broadcast, consumer } = separate();
	const reader = consumer.meta("video").subscribe();
	const info = trackMetaOf("video", consumer).info();
	expect(() => broadcast.createTrack("video", { priority: Number.NaN })).toThrow();
	await expect(info).rejects.toBeInstanceOf(Error);
	await expect(reader.recvGroup()).rejects.toBeInstanceOf(Error);
	broadcast.close();
});

test.each([true, false])("a released created track answers metadata as payload, finished: %p", async (finished) => {
	const { broadcast, consumer, requests } = separate();
	const track = defined(broadcast.createTrack("video", TIMED));
	writeAt(track, 10);
	writeAt(track, 20);
	const lazy = trackMetaOf("video", consumer);
	if (finished) track.finish();
	track.close();

	expect((await lazy.fetchGroup(10n)).start).toBe(10n);
	const history = lazy.subscribe({ ranges: [{ start: 10n, end: 19n }] });
	expect(defined(await history.recvGroup()).start).toBe(10n);
	expect(await queued(broadcast)).toBeUndefined();
	history.close();

	// A finished track stays inserted until it is removed, serving every read.
	const live = lazy.subscribe();
	if (finished) {
		expect(defined(await live.recvGroup()).start).toBe(20n);
		expect(await queued(broadcast)).toBeUndefined();
		broadcast.removeTrack("video");
		const removed = lazy.subscribe();
		expect(defined(await requests.requestedTrack()).meta).toBe(true);
		removed.close();
	} else {
		expect(defined(await requests.requestedTrack()).meta).toBe(true);
	}
	live.close();
	broadcast.close();
});
