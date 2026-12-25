import { expect, jest, onTestFinished, spyOn, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import { Once } from "@moq/signals";
import type * as announce from "../announced.ts";
import { AuthSession, Handle } from "../auth_session.ts";
import { useManualClock } from "../clock.test-util.ts";
import { Held } from "../connection/tokens.ts";
import { ProtocolViolation, SessionCode, StreamCode, Stream as StreamError, TimestampMismatch } from "../error.ts";
import { type Hop, toHop, UNKNOWN_HOP } from "../hop.ts";
import { hooks } from "../internal.ts";
import { createMockTransportPair, frameText, settlesWithin } from "../mock.ts";
import * as Path from "../path.ts";
import { encodeVarint, Reader, Stream } from "../stream.ts";
import { everyRange, withMax } from "../subscription.test-util.ts";
import { Tail } from "../tail.ts";
import { Timescale, Timestamp } from "../time.ts";
import * as track from "../track.ts";
import * as demandUtil from "../util/demand.ts";
import { RetiredTrackAlias } from "./aliases.ts";
import type * as Cluster from "./cluster.ts";
import { Connection } from "./connection.ts";
import { Fetch } from "./fetch.ts";
import * as Message from "./message.ts";
import * as Namespace from "./namespace.ts";
import { type GroupFlags, Group as GroupMessage, ObjectIdGap } from "./object.ts";
import { Parameters } from "./parameters.ts";
import type { Properties } from "./properties.ts";
import { PublishNamespace, PublishNamespaceUpdate } from "./publish_namespace.ts";
import { RequestError, RequestOk } from "./request.ts";
import { NativeSession } from "./session.ts";
import { Subscribe, SubscribeOk, SubscribeUpdate } from "./subscribe.ts";
import { SubscribeNamespace, SubscribeNamespaceEntry, SubscribeNamespaceEntryDone } from "./subscribe_namespace.ts";
import { Subscriber } from "./subscriber.ts";
import { TrackStatusOk, TrackStatusRequest } from "./track.ts";
import { ALPN, type IetfVersion, Version } from "./version.ts";

const manual = useManualClock();

const VERSION = Version.DRAFT_18;
/** Every draft, for behavior that must not depend on the draft. */
const VERSIONS = [Version.DRAFT_18, Version.DRAFT_20, Version.DRAFT_22, Version.DRAFT_23] as const;

/** Accept the next stream the subscriber opens. */
async function nextStream(transport: WebTransport, version: IetfVersion = VERSION): Promise<Stream> {
	const reader =
		transport.incomingBidirectionalStreams.getReader() as ReadableStreamDefaultReader<WebTransportBidirectionalStream>;
	try {
		const next = await reader.read();
		if (next.done) throw new Error("the session ended before the subscriber opened a stream");
		return new Stream({ readable: next.value.readable, writable: next.value.writable, version });
	} finally {
		reader.releaseLock();
	}
}

/**
 * Every peer is asked, whatever it declared. A peer with nothing to advertise answers
 * with an empty set, which costs one stream, and a peer that only answers when asked is
 * the one that would otherwise never be discovered.
 */
test("every peer is asked", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const session = new NativeSession(pair.server, VERSION, true);

	const subscriber = new Subscriber({ session });
	subscriber.wireRoutes();

	expect(await nextStream(pair.client)).toBeDefined();
});

/**
 * The other half of discovery: a peer that tells us unasked. Asking must not make us deaf
 * to a PUBLISH_NAMESPACE that arrives on its own stream instead.
 */
test("an unsolicited announcement lands", async () => {
	const version = Version.DRAFT_22;
	const pair = createMockTransportPair(ALPN.DRAFT_22);
	const session = new NativeSession(pair.server, version, true);
	const subscriber = new Subscriber({ session });

	const announced = subscriber.wireRoutes();

	// The question we asked, which this peer never answers.
	expect(await nextStream(pair.client)).toBeDefined();

	// What the connection dispatch does when a PUBLISH_NAMESPACE arrives instead.
	const stream = await Stream.open(pair.server, { version: version });
	const handler = subscriber.runPublishNamespace(
		new PublishNamespace({ requestId: 0n, trackNamespace: Path.from("surprise") }),
		stream,
	);

	const next = await announced.next();
	expect(next?.prefix).toBe(Path.from("surprise"));
	expect(next?.kind).toBe("start");

	// The handler holds the request open until the peer drops it, and withdraws the
	// namespace on the way out.
	const peer = await nextStream(pair.client);
	peer.writer.close();
	await peer.writer.closed;
	// A second advertisement is a processing barrier: the FIN must not retract the first.
	const second = await Stream.open(pair.server, { version: version });
	const other = subscriber.runPublishNamespace(
		new PublishNamespace({ requestId: 2n, trackNamespace: Path.from("sentinel") }),
		second,
	);
	expect(await announced.next()).toMatchObject({ prefix: Path.from("sentinel"), kind: "start" });
	peer.close();
	await handler;
	expect(await announced.next()).toMatchObject({
		prefix: Path.from("surprise"),
		kind: "end",
	});
	const secondPeer = await nextStream(pair.client);
	secondPeer.close();
	await other;
});

/**
 * A session without the Cluster extension names no publisher, so its advertisement carries
 * only the anonymous mark, and nothing goes in front of the 0.
 */
test("an advertisement with no path is anonymous", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const subscriber = new Subscriber({ session: new NativeSession(pair.server, VERSION, true) });
	const announced = subscriber.wireRoutes();
	expect(await nextStream(pair.client)).toBeDefined();

	const stream = await Stream.open(pair.server, { version: VERSION });
	void subscriber.runPublishNamespace(
		new PublishNamespace({ requestId: 0n, trackNamespace: Path.from("legacy") }),
		stream,
	);
	expect((await announced.next())?.route.hops).toEqual([UNKNOWN_HOP]);
});

/**
 * Answer the SUBSCRIBE_NAMESPACE the subscriber just opened, then hand back its stream so
 * the test can feed inline NAMESPACE entries down it.
 */
async function acceptSubscribeNamespace(transport: WebTransport, version: IetfVersion = VERSION): Promise<Stream> {
	const stream = await nextStream(transport, version);

	// Drain the request, then answer it.
	await stream.reader.u53();
	await SubscribeNamespace.decode(stream.reader, version);
	await stream.writer.u53(RequestOk.id);
	await new RequestOk().encode(stream.writer, version);

	return stream;
}

/** Advertise `path` inline on a SUBSCRIBE_NAMESPACE stream. */
async function inlineNamespace(
	stream: Stream,
	path: Path.Valid,
	cluster?: Cluster.Advert,
	version: IetfVersion = VERSION,
): Promise<void> {
	await stream.writer.u53(SubscribeNamespaceEntry.id);
	await new SubscribeNamespaceEntry({ suffix: path, params: cluster && { cluster } }).encode(stream.writer, version);
}

/**
 * Advertise a path nothing else uses and wait for it, which proves the entries written
 * before it on the same stream have been read. Announcing an already-announced path is
 * silent by design, so it cannot be waited on directly.
 */
async function syncInline(stream: Stream, announced: announce.WireRoutes, cluster?: Cluster.Advert): Promise<void> {
	await inlineNamespace(stream, Path.from("sentinel"), cluster);
	expect(await announced.next()).toMatchObject({
		prefix: Path.from("sentinel"),
		kind: "start",
	});
}

/**
 * A peer may advertise one namespace both ways on a session: an unsolicited
 * PUBLISH_NAMESPACE and an inline NAMESPACE answering our own SUBSCRIBE_NAMESPACE are two
 * messages about one source, and the MoQ Solicit draft requires us to tolerate it.
 *
 * The unsolicited request ending must not retract what the subscription still holds, or a
 * watcher drops a broadcast that is still being published.
 */
test("an announcement survives until both of its sources end", async () => {
	using clock = manual();
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const session = new NativeSession(pair.server, VERSION, true);
	const subscriber = new Subscriber({ session });

	const announced = subscriber.wireRoutes();
	const subscription = await acceptSubscribeNamespace(pair.client);

	// Unsolicited first, then the same path inline on the subscription.
	const request = await Stream.open(pair.server, { version: VERSION });
	const handler = subscriber.runPublishNamespace(
		new PublishNamespace({ requestId: 0n, trackNamespace: Path.from("both") }),
		request,
	);
	expect(await announced.next()).toMatchObject({ prefix: Path.from("both"), kind: "start" });

	await inlineNamespace(subscription, Path.from("both"));
	await syncInline(subscription, announced);

	// The unsolicited request goes away. The subscription still advertises the path, so
	// nothing has been withdrawn and there is nothing for the consumer to hear.
	const peer = await nextStream(pair.client);
	peer.close();
	await handler;

	const offline = announced.next();
	expect(await settlesWithin(offline, clock, Duration.millis(250))).toBe(false);

	await subscription.writer.u53(SubscribeNamespaceEntryDone.id);
	await new SubscribeNamespaceEntryDone({ suffix: Path.from("both") }).encode(subscription.writer, VERSION);
	expect(await offline).toMatchObject({ prefix: Path.from("both"), kind: "end" });
	announced.close();
	subscription.close();
	session.close();
});

test("announced lists routes beneath the prefix unless covering asks for those above it too", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const subscriber = new Subscriber({ session: new NativeSession(pair.server, VERSION, true) });
	const prefix = Path.from("room/lobby");
	const listed = subscriber.wireRoutes(prefix);
	const covering = subscriber.wireRoutes(prefix, { covering: true });

	// `room` could serve `room/lobby/chat`, but it lies above the prefix; `other` lies nowhere near it.
	for (const [requestId, path] of [
		[0n, "room"],
		[1n, "other"],
		[2n, "room/lobby/chat"],
	] as const) {
		const request = await Stream.open(pair.server, { version: VERSION });
		void subscriber.runPublishNamespace(
			new PublishNamespace({ requestId, trackNamespace: Path.from(path) }),
			request,
		);
	}
	expect(await covering.next()).toMatchObject({ prefix: Path.from("room"), kind: "start" });
	expect(await covering.next()).toMatchObject({ prefix: Path.from("room/lobby/chat"), kind: "start" });
	expect(await listed.next()).toMatchObject({ prefix: Path.from("room/lobby/chat"), kind: "start" });

	listed.close();
	covering.close();
});

test("a starred announcement is never listed", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const subscriber = new Subscriber({ session: new NativeSession(pair.server, VERSION, true) });
	const listed = subscriber.wireRoutes();

	// No origin accepts a `*`, so a listing never reports one.
	for (const [requestId, path] of [
		[0n, "room/*"],
		[1n, "room/ok"],
	] as const) {
		const request = await Stream.open(pair.server, { version: VERSION });
		void subscriber.runPublishNamespace(
			new PublishNamespace({ requestId, trackNamespace: Path.from(path) }),
			request,
		);
	}
	expect(await listed.next()).toMatchObject({ prefix: Path.from("room/ok"), kind: "start" });

	listed.close();
});

test("a prefix no request can carry is refused before anything is asked", () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const subscriber = new Subscriber({ session: new NativeSession(pair.server, VERSION, true) });
	expect(() => subscriber.wireRoutes(Path.from("room/*"))).toThrow(Path.InvalidPrefix);
	expect(() => subscriber.wireRoutes(Path.from("a".repeat(Path.MAX_BYTES + 1)))).toThrow("bytes");
});

/**
 * A stream owns every advertisement it carried, so losing it retracts them: closing a
 * subscription withdraws nothing on the wire, since NAMESPACE_DONE is what does that.
 * Whatever is still live outlived its channel, and a count left behind would pin the path
 * for the rest of the session, for every other consumer too.
 */
test("a subscription that dies releases what it advertised", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const session = new NativeSession(pair.server, VERSION, true);
	const subscriber = new Subscriber({ session });

	// Two feeds, so one outlives the stream that carries the advertisement.
	const doomed = subscriber.wireRoutes();
	const streamA = await acceptSubscribeNamespace(pair.client);
	const survivor = subscriber.wireRoutes();
	await acceptSubscribeNamespace(pair.client);

	await inlineNamespace(streamA, Path.from("orphan"));
	expect(await doomed.next()).toMatchObject({ prefix: Path.from("orphan"), kind: "start" });
	expect(await survivor.next()).toMatchObject({ prefix: Path.from("orphan"), kind: "start" });

	// The stream that advertised it goes away without a NAMESPACE_DONE: lost, not withdrawn.
	streamA.writer.close();

	expect(await survivor.next()).toMatchObject({ prefix: Path.from("orphan"), kind: "offline" });
});

/**
 * The read loop is not awaited when the local consumer closes first, and closing the
 * stream cancels the transport without discarding what the reader already buffered. An
 * entry that decodes after the teardown must not take a reference, or the path is pinned
 * for the session with nobody left to release it.
 */
test("an entry buffered past a consumer close does not pin the path", async () => {
	using clock = manual();
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const session = new NativeSession(pair.server, VERSION, true);
	const subscriber = new Subscriber({ session });

	const announced = subscriber.wireRoutes();
	const subscription = await acceptSubscribeNamespace(pair.client);

	// Both entries land in one chunk, so the second is buffered while the first is being
	// delivered. Closing the consumer then races the loop that would attach it.
	await inlineNamespace(subscription, Path.from("first"));
	await inlineNamespace(subscription, Path.from("buffered"));

	announced.close();
	// The peer ends its half on the cancel, so the request leaves the wire.
	subscription.writer.close();

	// Whatever the loop managed to attach, the stream gave back on its way out.
	await clock.advance(Duration.ZERO);

	const fresh = subscriber.wireRoutes();
	await acceptSubscribeNamespace(pair.client);
	expect(await settlesWithin(fresh.next(), clock, Duration.millis(250))).toBe(false);
});

/** The Hop IDs a cluster-negotiated session declared, ours first. */
const SELF: Hop = toHop(7n);
const PEER: Hop = toHop(9n);

/**
 * A peer that knows our Hop ID never advertises a path that already ran through us, so
 * this is the backstop for one that does not conform: subscribing via such a path would
 * route us back to ourselves, so the advertisement is dropped rather than announced.
 */
test("an inline NAMESPACE that looped back through us is dropped", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const session = new NativeSession(pair.server, VERSION, true);
	const subscriber = new Subscriber({ session, cluster: { self: SELF, peer: PEER } });

	const announced = subscriber.wireRoutes();
	const subscription = await acceptSubscribeNamespace(pair.client);

	// Ours coming back, then someone else's. Only the second is news.
	await inlineNamespace(subscription, Path.from("mine"), { hops: [SELF, PEER], cost: 0n });
	await syncInline(subscription, announced, { hops: [PEER], cost: 0n });
});

/**
 * An advertisement is updated in place, by re-sending it on the stream that carries it. One
 * that now loops back has re-parented onto a route we cannot subscribe over, so the path is
 * gone even though the message says active.
 */
test("an inline NAMESPACE that starts looping back is retracted", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const session = new NativeSession(pair.server, VERSION, true);
	const subscriber = new Subscriber({ session, cluster: { self: SELF, peer: PEER } });

	const announced = subscriber.wireRoutes();
	const subscription = await acceptSubscribeNamespace(pair.client);

	await inlineNamespace(subscription, Path.from("theirs"), { hops: [PEER], cost: 0n });
	expect(await announced.next()).toMatchObject({ prefix: Path.from("theirs"), kind: "start" });

	await inlineNamespace(subscription, Path.from("theirs"), { hops: [SELF, PEER], cost: 0n });
	expect(await announced.next()).toMatchObject({ prefix: Path.from("theirs"), kind: "offline" });
});

/**
 * NAMESPACE has no REQUEST_UPDATE, so a peer reprices one by re-sending it. The repeat is
 * neither a duplicate nor a retraction: the stored route changes and consumers hear
 * `update`.
 */
test("a repeated NAMESPACE reprices in place", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const session = new NativeSession(pair.server, VERSION, true);
	const subscriber = new Subscriber({ session, cluster: { self: SELF, peer: PEER } });

	const announced = subscriber.wireRoutes();
	const subscription = await acceptSubscribeNamespace(pair.client);

	await inlineNamespace(subscription, Path.from("theirs"), { hops: [PEER], cost: 4n });
	expect(await announced.next()).toMatchObject({
		prefix: Path.from("theirs"),
		kind: "start",
		route: { hops: [PEER], cost: 4n },
	});

	await inlineNamespace(subscription, Path.from("theirs"), { hops: [PEER], cost: 0n });
	expect(await announced.next()).toMatchObject({
		prefix: Path.from("theirs"),
		kind: "update",
		route: { hops: [PEER], cost: 0n },
	});
});

/** The same rule on the other kind of advertisement, which is a request we can refuse. */
test("a PUBLISH_NAMESPACE that looped back through us is refused", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const session = new NativeSession(pair.server, VERSION, true);
	const subscriber = new Subscriber({ session, cluster: { self: SELF, peer: PEER } });

	const announced = subscriber.wireRoutes();
	const subscription = await acceptSubscribeNamespace(pair.client);

	const request = await Stream.open(pair.server, { version: VERSION });
	await subscriber.runPublishNamespace(
		new PublishNamespace({
			requestId: 0n,
			trackNamespace: Path.from("mine"),
			params: { cluster: { hops: [SELF, PEER], cost: 0n } },
		}),
		request,
	);

	const peer = await nextStream(pair.client);
	expect(await peer.reader.u53()).toBe(RequestError.id);
	const err = await RequestError.decode(peer.reader, VERSION);
	// UNINTERESTED, draft-22 section 16.11.2: stop offering us this namespace.
	expect(err.errorCode).toBe(0x20);

	// Refused, so nothing was announced: the sentinel is the first thing a consumer hears.
	await syncInline(subscription, announced, { hops: [PEER], cost: 0n });
});

/**
 * The cluster draft requires closing the session over an advertisement missing its HOP_PATH,
 * not just the stream that carried it: a peer that broke the protocol once would otherwise
 * repeat it on the next SUBSCRIBE_NAMESPACE.
 */
test("a NAMESPACE missing its hop path closes the session", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const session = new NativeSession(pair.server, VERSION, true);
	const subscriber = new Subscriber({ session, cluster: { self: SELF, peer: PEER } });

	subscriber.wireRoutes();
	const subscription = await acceptSubscribeNamespace(pair.client);

	// The base form, which a negotiated session must never send.
	await subscription.writer.u53(SubscribeNamespaceEntry.id);
	await new SubscribeNamespaceEntry({ suffix: Path.from("nohops") }).encode(subscription.writer, VERSION);

	await pair.server.closed;
});

test("a malformed PUBLISH_NAMESPACE update closes the session", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const control = await Stream.open(pair.server, { version: VERSION });
	const connection = new Connection({
		url: new URL("https://example.com"),
		quic: pair.server,
		control,
		version: VERSION,
		client: false,
		cluster: { self: SELF, peer: PEER },
	});
	const logged = spyOn(console, "error").mockImplementation(() => void 0);

	try {
		const request = await Stream.open(pair.client, { version: VERSION });
		await request.writer.u53(PublishNamespace.id);
		await new PublishNamespace({
			requestId: 0n,
			trackNamespace: Path.from("theirs"),
			params: { cluster: { hops: [PEER], cost: 0n } },
		}).encode(request.writer, VERSION);

		expect(await request.reader.u53()).toBe(RequestOk.id);
		await RequestOk.decode(request.reader, VERSION);

		// The body promises a parameter block after the request ID but ends first.
		await request.writer.u53(PublishNamespaceUpdate.id);
		await request.writer.u16(1);
		await request.writer.u8(3);

		await pair.server.closed;
	} finally {
		logged.mockRestore();
		connection.abort();
	}
});

/**
 * An advertisement is updated in place with REQUEST_UPDATE on the stream that carries it,
 * and each update is acknowledged. One re-parented onto a route through us is unusable,
 * so the announcement has to go even though the stream stays open, and a later clean
 * path on the same stream brings it back.
 */
test("a PUBLISH_NAMESPACE update that starts looping back is detached", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const session = new NativeSession(pair.server, VERSION, true);
	const subscriber = new Subscriber({ session, cluster: { self: SELF, peer: PEER } });

	const announced = subscriber.wireRoutes();
	await acceptSubscribeNamespace(pair.client);

	// Published by 11, relayed by the peer. Every update keeps that publisher.
	const publisher = toHop(11n);
	const request = await Stream.open(pair.server, { version: VERSION });
	const handler = subscriber.runPublishNamespace(
		new PublishNamespace({
			requestId: 0n,
			trackNamespace: Path.from("theirs"),
			params: { cluster: { hops: [publisher, PEER], cost: 0n } },
		}),
		request,
	);
	expect(await announced.next()).toMatchObject({ prefix: Path.from("theirs"), kind: "start" });

	const peer = await nextStream(pair.client);
	expect(await peer.reader.u53()).toBe(RequestOk.id);
	await RequestOk.decode(peer.reader, VERSION);

	// The peer re-parents the namespace onto a route that runs back through us.
	await peer.writer.u53(PublishNamespaceUpdate.id);
	await new PublishNamespaceUpdate({ requestId: 3n, update: { hops: [publisher, SELF, PEER] } }).encode(
		peer.writer,
		VERSION,
	);

	expect(await announced.next()).toMatchObject({ prefix: Path.from("theirs"), kind: "offline" });
	expect(await peer.reader.u53()).toBe(RequestOk.id);
	await RequestOk.decode(peer.reader, VERSION);

	// A clean path again, with the cost alongside: the path it lands on is the one held.
	await peer.writer.u53(PublishNamespaceUpdate.id);
	await new PublishNamespaceUpdate({ requestId: 5n, update: { hops: [publisher, PEER], cost: 0n } }).encode(
		peer.writer,
		VERSION,
	);
	expect(await announced.next()).toMatchObject({ prefix: Path.from("theirs"), kind: "start" });
	expect(await peer.reader.u53()).toBe(RequestOk.id);
	await RequestOk.decode(peer.reader, VERSION);

	peer.close();
	await handler;
});

/**
 * REQUEST_UPDATE keeps an omitted parameter, so an explicit ROUTE_COST of 0 lands on the
 * path already held without disturbing the announcement. Consumers hear `update` with the
 * new cost; the stream ending is what retracts it.
 */
test("a PUBLISH_NAMESPACE repricing is acknowledged in place", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const session = new NativeSession(pair.server, VERSION, true);
	const subscriber = new Subscriber({ session, cluster: { self: SELF, peer: PEER } });

	const announced = subscriber.wireRoutes();
	await acceptSubscribeNamespace(pair.client);

	const request = await Stream.open(pair.server, { version: VERSION });
	const handler = subscriber.runPublishNamespace(
		new PublishNamespace({
			requestId: 0n,
			trackNamespace: Path.from("theirs"),
			params: { cluster: { hops: [PEER], cost: 4n } },
		}),
		request,
	);
	expect(await announced.next()).toMatchObject({
		prefix: Path.from("theirs"),
		kind: "start",
		route: { hops: [PEER], cost: 4n },
	});

	const peer = await nextStream(pair.client);
	expect(await peer.reader.u53()).toBe(RequestOk.id);
	await RequestOk.decode(peer.reader, VERSION);

	await peer.writer.u53(PublishNamespaceUpdate.id);
	await new PublishNamespaceUpdate({ requestId: 3n, update: { cost: 0n } }).encode(peer.writer, VERSION);
	expect(await peer.reader.u53()).toBe(RequestOk.id);
	await RequestOk.decode(peer.reader, VERSION);
	expect(await announced.next()).toMatchObject({
		prefix: Path.from("theirs"),
		kind: "update",
		route: { hops: [PEER], cost: 0n },
	});

	// Still announced: the stream ending is what retracts it.
	peer.close();
	await handler;
	expect(await announced.next()).toMatchObject({ prefix: Path.from("theirs"), kind: "end" });
});

/**
 * An update whose first Hop ID differs names a different publisher. It still updates the
 * advertisement in place, the stream stays open, and the path names the same broadcast, so
 * the next consume shares it.
 */
test("a PUBLISH_NAMESPACE update that changes the publisher applies in place", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const session = new NativeSession(pair.server, VERSION, true);
	const subscriber = new Subscriber({ session, cluster: { self: SELF, peer: PEER } });

	const announced = subscriber.wireRoutes();
	await acceptSubscribeNamespace(pair.client);

	const request = await Stream.open(pair.server, { version: VERSION });
	const handler = subscriber.runPublishNamespace(
		new PublishNamespace({
			requestId: 0n,
			trackNamespace: Path.from("theirs"),
			params: { cluster: { hops: [toHop(11n), PEER], cost: 0n } },
		}),
		request,
	);
	expect(await announced.next()).toMatchObject({ prefix: Path.from("theirs"), kind: "start" });

	const peer = await nextStream(pair.client);
	expect(await peer.reader.u53()).toBe(RequestOk.id);
	await RequestOk.decode(peer.reader, VERSION);
	const held = subscriber.consume(Path.from("theirs"));

	await peer.writer.u53(PublishNamespaceUpdate.id);
	await new PublishNamespaceUpdate({ requestId: 3n, update: { hops: [toHop(8n), PEER] } }).encode(
		peer.writer,
		VERSION,
	);
	expect(await peer.reader.u53()).toBe(RequestOk.id);
	await RequestOk.decode(peer.reader, VERSION);
	expect(await announced.next()).toMatchObject({
		prefix: Path.from("theirs"),
		kind: "update",
		route: { hops: [toHop(8n), PEER] },
	});

	expect(subscriber.consume(Path.from("theirs")).closed).toBe(held.closed);
	expect(held.closed.peek()).toBeUndefined();

	// Still announced: the stream ending is what retracts it.
	peer.close();
	await handler;
	expect(await announced.next()).toMatchObject({ prefix: Path.from("theirs"), kind: "end" });
});

test("a consumed broadcast refuses to list its tracks rather than claim it has none", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const session = new NativeSession(pair.server, VERSION, true);
	const subscriber = new Subscriber({ session, cluster: { self: SELF, peer: PEER } });
	const consumer = subscriber.consume(Path.from("theirs"));
	await expect(consumer.tracks().next()).rejects.toThrow("does not support track listing over moq-transport");
	// A later reader asks again, and is refused again.
	await expect(consumer.tracks().next()).rejects.toThrow("does not support track listing over moq-transport");
	consumer.close();
});

/** The alias the group streams below are published on. */
const ALIAS = 9n;

/** Group flags for a plain subgroup stream: no extensions, no subgroup id, no properties. */
function groupFlags(firstObject: boolean): GroupFlags {
	return {
		hasExtensions: false,
		hasSubgroup: false,
		hasSubgroupObject: false,
		hasEnd: true,
		hasPriority: true,
		firstObject,
	};
}

/**
 * The objects of a subgroup stream, written by hand.
 *
 * `deltas` are the raw Object ID Deltas, which is the whole point: a publisher trimming a
 * group's head puts the first object's absolute id there, and nothing on our side will
 * encode that.
 */
function encodeObjects(deltas: number[]): Uint8Array {
	const bytes: number[] = [];
	for (const delta of deltas) {
		const payload = new TextEncoder().encode(`object ${delta}`);
		// Every field here is under 64, so each is a one-byte varint.
		bytes.push(delta, payload.byteLength, ...payload);
	}
	return new Uint8Array(bytes);
}

/**
 * A subscriber with one track subscribed and answered, which is what registers {@link ALIAS}
 * and lets a group stream naming it be handled.
 */
async function subscribeTrack({
	version = VERSION,
	properties = {},
	subscription,
}: {
	version?: IetfVersion;
	properties?: Properties;
	subscription?: track.Subscription;
} = {}): Promise<{
	subscriber: Subscriber;
	track: track.Subscriber;
	pair: ReturnType<typeof createMockTransportPair>;
}> {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const session = new NativeSession(pair.server, version, true);
	const subscriber = new Subscriber({ session });

	const consumer = subscriber
		.consume(Path.from("room"))
		.track("video")
		.subscribe(
			subscription ??
				withMax({
					...track.Subscription.default(),
					delay: { max: Duration.ZERO },
					ranges: [{ start: { live: { min: Duration.ZERO, max: Duration.ZERO } } }],
				}),
		);

	const peer = await nextStream(pair.client);
	peer.reader.version = version;
	peer.writer.version = version;

	expect(await peer.reader.u53()).toBe(Subscribe.id);
	await Subscribe.decode(peer.reader, version);
	await peer.writer.u53(SubscribeOk.id);
	await new SubscribeOk({ trackAlias: ALIAS, properties }).encode(peer.writer, version);

	return { subscriber, track: consumer, pair };
}

/** The session credential `params` carry, as text. */
function carried(params: Parameters): string | undefined {
	const [token] = params.tokens;
	return token === undefined ? undefined : new TextDecoder().decode(token.value);
}

/**
 * A subscription carries the session credential on its SUBSCRIBE, and once the credential
 * changes, REQUEST_UPDATE carries the new one: a previous-release acceptor renews only the
 * request a token arrives on.
 */
test("a subscription carries and renews the session credential", async () => {
	for (const version of VERSIONS) {
		const pair = createMockTransportPair(ALPN.DRAFT_18);
		const session = new NativeSession(pair.server, version, true);
		const auth = new AuthSession({
			requests: true,
			peerGrant: { publish: new Path.Prefixes(), subscribe: new Path.Prefixes() },
		});
		auth.carry(new TextEncoder().encode("first"), false);
		const subscriber = new Subscriber({ session, auth });
		const consumer = subscriber.consume(Path.from("room")).track("video").subscribe();

		const peer = await nextStream(pair.client, version);
		expect(await peer.reader.u53()).toBe(Subscribe.id);
		const subscribe = await Message.decode(peer.reader, async (r) => {
			await r.u62();
			await Namespace.decodeTrack(r);
			return Parameters.decode(r, version, "subscribe");
		});
		expect(carried(subscribe)).toBe("first");
		await peer.writer.u53(SubscribeOk.id);
		await new SubscribeOk({ trackAlias: ALIAS }).encode(peer.writer, version);

		auth.renew(new TextEncoder().encode("second"));
		expect(await peer.reader.u53()).toBe(SubscribeUpdate.id);
		const update = await SubscribeUpdate.decode(peer.reader, version);
		expect(carried(update.parameters)).toBe("second");
		expect(update.parameters.subscriberPriority).toBeUndefined();

		consumer.close();
		auth.close();
	}
});

/** A SUBSCRIBE_NAMESPACE carries the session credential, and renews it as a subscription does. */
test("a SUBSCRIBE_NAMESPACE carries and renews the session credential", async () => {
	for (const version of VERSIONS) {
		const pair = createMockTransportPair(ALPN.DRAFT_18);
		const session = new NativeSession(pair.server, version, true);
		const auth = new AuthSession({
			requests: true,
			peerGrant: { publish: new Path.Prefixes(), subscribe: new Path.Prefixes() },
		});
		auth.carry(new TextEncoder().encode("first"), false);
		const subscriber = new Subscriber({ session, auth });
		const announced = subscriber.wireRoutes();

		const peer = await nextStream(pair.client, version);
		expect(await peer.reader.u53()).toBe(SubscribeNamespace.id);
		const request = await Message.decode(peer.reader, async (r) => {
			await r.u62();
			await Namespace.decode(r);
			return Parameters.decode(r, version, "subscribe-namespace");
		});
		expect(carried(request)).toBe("first");
		await peer.writer.u53(RequestOk.id);
		await new RequestOk({}).encode(peer.writer, version);

		auth.renew(new TextEncoder().encode("second"));
		expect(await peer.reader.u53()).toBe(SubscribeUpdate.id);
		const update = await SubscribeUpdate.decode(peer.reader, version);
		expect(carried(update.parameters)).toBe("second");
		// The answer is read in place of an entry.
		await peer.writer.u53(RequestOk.id);
		await new RequestOk({}).encode(peer.writer, version);
		await peer.writer.u53(SubscribeNamespaceEntry.id);
		await new SubscribeNamespaceEntry({ suffix: Path.from("x") }).encode(peer.writer, version);
		expect(await announced.next()).toMatchObject({ prefix: Path.from("x"), kind: "start" });

		announced.close();
		auth.close();
	}
});

// A refusal already ended the request: a reset back would tell the publisher we failed. The
// track fails with what the refusal asked for, so a relay can pass its Retry Interval on.
test("a refused SUBSCRIBE or SUBSCRIBE_NAMESPACE ends its stream cleanly", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const subscriber = new Subscriber({ session: new NativeSession(pair.server, VERSION, true) });
	const refuse = async (peer: Stream) => {
		await peer.writer.u53(RequestError.id);
		const refusal = new RequestError({ errorCode: 0x10, reasonPhrase: "not here", retryInterval: 5000n });
		await refusal.encode(peer.writer, VERSION);
		peer.writer.close();
	};

	const announced = subscriber.wireRoutes();
	const namespace = await nextStream(pair.client);
	expect(await namespace.reader.u53()).toBe(SubscribeNamespace.id);
	await SubscribeNamespace.decode(namespace.reader, VERSION);
	await refuse(namespace);
	expect(await namespace.reader.done()).toBe(true);
	announced.close();

	const track = subscriber.consume(Path.from("room")).track("video").subscribe();
	const subscribe = await nextStream(pair.client);
	expect(await subscribe.reader.u53()).toBe(Subscribe.id);
	await Subscribe.decode(subscribe.reader, VERSION);
	await refuse(subscribe);
	expect(await subscribe.reader.done()).toBe(true);
	expect(await track.closed).toMatchObject({ condition: "does_not_exist", retryInterval: 5000n });
	track.close();
});

/** One object carrying `properties` as its raw extension bytes, then a one-byte payload. */
function encodeStamped(properties: number[]): Uint8Array {
	// Every field here is under 64, so each is a one-byte varint.
	return new Uint8Array([0, properties.length, ...properties, 1, 42]);
}

/** A group stream header whose objects carry extensions. */
function stampedGroup(groupId: bigint): GroupMessage {
	return new GroupMessage({
		trackAlias: ALIAS,
		groupId,
		subGroupId: 0n,
		publisherPriority: 0,
		flags: { ...groupFlags(true), hasExtensions: true },
	});
}

test("a track without TIMESCALE arrives untimed, even if an object carries a Timestamp", async () => {
	const { subscriber, track } = await subscribeTrack();
	expect((await track.info()).timescale).toBeNull();

	// Property 0x10 (Timestamp) = 5, with no units to read it in.
	await subscriber.handleGroup(stampedGroup(0n), new Reader(undefined, encodeStamped([0x10, 5]), VERSION));
	const group = await track.ordered().nextGroup();
	const frame = await group?.readFrame();
	expect(frame?.payload).toEqual(new Uint8Array([42]));
	// Its group's key, not the object's Timestamp.
	expect(frame?.timestamp).toEqual(Timestamp.unscaled(0n));
	track.close();
});

// A SUBSCRIBE_OK refused before its alias is bound (here, a cache window past safe milliseconds)
// retires the alias, so a group that overtook it is dropped as a straggler rather than left waiting
// for a binding that never comes, or handed to the next track reusing the alias.
test("a group that overtook a refused SUBSCRIBE_OK is dropped", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const subscriber = new Subscriber({ session: new NativeSession(pair.server, VERSION, true) });
	const track = subscriber.consume(Path.from("room")).track("video").subscribe();
	const peer = await nextStream(pair.client);
	expect(await peer.reader.u53()).toBe(Subscribe.id);
	await Subscribe.decode(peer.reader, VERSION);
	const reader = new Reader(undefined, encodeObjects([0]), VERSION);
	const stop = spyOn(reader, "stop");
	const early = subscriber.handleGroup(stampedGroup(0n), reader);
	await peer.writer.u53(SubscribeOk.id);
	await new SubscribeOk({ trackAlias: ALIAS, properties: { maxCacheDuration: 1n << 60n } }).encode(
		peer.writer,
		VERSION,
	);
	await early;
	expect(stop.mock.calls[0]?.[0]).toBeInstanceOf(RetiredTrackAlias);
	expect(await track.closed).toBeInstanceOf(RangeError);
	stop.mockRestore();
	track.close();
});

test.each(VERSIONS)(
	"%p: a received frame's time is Group ID + Object ID - TIMESTAMP_TIE in ID_TIMESCALE",
	async (version) => {
		const { subscriber, track } = await subscribeTrack({ version, properties: { timescale: Timescale.MICRO } });
		expect((await track.info()).timescale).toBe(Timescale.MICRO);

		// LOC's 0x08 (Timescale) = 1 and 0x10 (Timestamp) = 5 are ignored; object 0 gets 7 + 0 = 7,
		// and object 1 (no properties) gets 7 + 1 = 8.
		const objects = new Uint8Array([...encodeStamped([0x08, 1, 0x08, 5]), ...encodeStamped([])]);
		await subscriber.handleGroup(stampedGroup(7n), new Reader(undefined, objects, version));
		const group = await track.ordered().nextGroup();
		for (let i = 0; i < 2; i++) {
			const frame = await group?.readFrame();
			expect(frame?.payload).toEqual(new Uint8Array([42]));
			expect(frame?.timestamp).toEqual(new Timestamp(7 + i, Timescale.MICRO));
		}
		expect(track.closed.peek()).toBeUndefined();
		track.close();
	},
);

test.each(VERSIONS)("%p: GROUP_FIN alone before END_OF_TRACK ends after the empty group", async (version) => {
	const { subscriber, track } = await subscribeTrack({ version, properties: { timescale: Timescale.MICRO } });
	const props = [...encodeVarint(0x40b74, version), 0];
	const objects = Uint8Array.of(40, props.length, ...props, 0, 0, 0, 0, 0, 4);
	await subscriber.handleGroup(stampedGroup(7n), new Reader(undefined, objects, version));
	expect(hooks.subscriberEnd(track)).toEqual({ group: 8n, frame: 0 });
	track.close();
});

test.each(VERSIONS)("%p: an opaque relay preserves GROUP_FIN beside an ordinary empty object", async (version) => {
	const { subscriber, track } = await subscribeTrack({
		version,
		properties: { timescale: Timescale.MICRO },
		subscription: withMax({ delay: { max: null }, ranges: [{ start: 7n }] }),
	});
	// A stock server forwards the properties verbatim. No SETUP option, media codec or end status.
	const props = [...encodeVarint(0x40b72, version), 1, 2, 0];
	const objects = Uint8Array.of(...encodeStamped([]), 0, 0, 0, 0, 0, props.length, ...props, 0, 0);
	await subscriber.handleGroup(stampedGroup(7n), new Reader(undefined, objects, version));
	const group = await track.ordered().nextGroup();
	expect((await group?.readFrame())?.payload).toEqual(Uint8Array.of(42));
	expect((await group?.readFrame())?.payload).toEqual(new Uint8Array(0));
	expect(await group?.readFrame()).toBeUndefined();
	expect(group?.end).toBe(8n);
	track.close();
});

test.each(VERSIONS)(
	"%p: a timed group whose first object misses its Group ID is refused, not the track",
	async (version) => {
		const { subscriber, track } = await subscribeTrack({ version, properties: { timescale: Timescale.MICRO } });
		// FIRST_OBJECT, but at Object ID 3: time 7 + 3, past the group's start.
		const reader = new Reader(undefined, new Uint8Array([3, 0, 1, 42]), version);
		const stop = spyOn(reader, "stop");
		await subscriber.handleGroup(stampedGroup(7n), reader);

		expect(stop).toHaveBeenCalledTimes(1);
		expect(stop.mock.calls[0][0]).toBeInstanceOf(TimestampMismatch);
		expect(track.closed.peek()).toBeUndefined();
		stop.mockRestore();
		track.close();
	},
);

test.each(VERSIONS)(
	"%p: a compact subgroup stream's later objects carry sparse timestamp ID deltas",
	async (version) => {
		const { subscriber, track } = await subscribeTrack({ version, properties: { timescale: Timescale.MICRO } });
		// The first Object ID names subgroup 0; the next delta of 32 is Object ID 33.
		const objects = new Uint8Array([0, 1, 42, 32, 1, 43]);
		const header = new GroupMessage({
			trackAlias: ALIAS,
			groupId: 7n,
			subGroupId: 0n,
			publisherPriority: 0,
			flags: { ...groupFlags(true), hasSubgroupObject: true },
		});
		await subscriber.handleGroup(header, new Reader(undefined, objects, version));
		const group = await track.ordered().nextGroup();
		const first = await group?.readFrame();
		expect(first?.timestamp).toEqual(new Timestamp(7, Timescale.MICRO));
		const second = await group?.readFrame();
		expect(second?.payload).toEqual(new Uint8Array([43]));
		expect(second?.timestamp).toEqual(new Timestamp(40, Timescale.MICRO));
		expect(track.closed.peek()).toBeUndefined();
		track.close();
	},
);

test("a group whose key no timestamp holds is refused, not the track", async () => {
	for (const properties of [{ timescale: Timescale.MICRO }, {}]) {
		const { subscriber, track } = await subscribeTrack({ properties });
		const reader = new Reader(undefined, encodeStamped([]), VERSION);
		const stop = spyOn(reader, "stop");

		await subscriber.handleGroup(stampedGroup(1n << 53n), reader);

		expect(stop).toHaveBeenCalledTimes(1);
		const err = stop.mock.calls[0][0];
		expect(err).toBeInstanceOf(StreamError);
		expect((err as StreamError).code).toBe(StreamCode.NotSupported);
		expect(track.closed.peek()).toBeUndefined();
		stop.mockRestore();
		track.close();
	}
});

test("a Prior Group ID Gap skips the keys just below its group", async () => {
	const { subscriber, track } = await subscribeTrack();
	await subscriber.handleGroup(stampedGroup(0n), new Reader(undefined, encodeStamped([]), VERSION));
	// Property 0x3C (Prior Group ID Gap) = 3, inside Immutable Properties (0x0b) on the second
	// object too: once per group, so the agreeing repeat changes nothing.
	const objects = new Uint8Array([...encodeStamped([0x3c, 3]), ...encodeStamped([0x0b, 2, 0x3c, 3])]);
	await subscriber.handleGroup(stampedGroup(5n), new Reader(undefined, objects, VERSION));

	expect(hooks.skippedBelow(track, 5n)).toBe(3n);
	// Group 1 is not named, so it may still arrive.
	expect(hooks.skippedBelow(track, 2n)).toBe(0n);
	expect(track.closed.peek()).toBeUndefined();
	track.close();
});

test("a Prior Group ID Gap reaching below group 0 or repeated in one object is a malformed track", async () => {
	for (const [groupId, properties] of [
		[2n, [0x3c, 3]],
		[5n, [0x3c, 1, 0, 1]],
	] as const) {
		const { subscriber, track } = await subscribeTrack();
		const reader = new Reader(undefined, encodeStamped([...properties]), VERSION);
		const stop = spyOn(reader, "stop");

		await subscriber.handleGroup(stampedGroup(groupId), reader);

		const err = stop.mock.calls[0][0];
		expect(err).toBeInstanceOf(StreamError);
		expect((err as StreamError).code).toBe(StreamCode.MalformedTrack);
		expect(track.closed.peek()).toBe(err as StreamError);
		stop.mockRestore();
	}
});

test("a compact END_OF_TRACK at object 5 with properties is subgroup 5, refused without ending the track", async () => {
	for (const version of [Version.DRAFT_18]) {
		const { subscriber, track } = await subscribeTrack({ version });
		const header = stampedGroup(0n);
		header.flags.hasSubgroupObject = true;
		// Object ID 5, one unknown integer property, an empty payload, then END_OF_TRACK.
		const reader = new Reader(undefined, new Uint8Array([5, 2, 0x20, 7, 0, 4]), version);
		const stop = spyOn(reader, "stop");

		await subscriber.handleGroup(header, reader);

		expect((stop.mock.calls[0][0] as Error).message).toBe("subgroups are not supported");
		expect(track.closed.peek()).toBeUndefined();
		stop.mockRestore();
	}
});

test("older peer without priority property inherits the default publisher priority", async () => {
	const { subscriber, track } = await subscribeTrack();
	expect((await track.info()).priority).toBe(127 - 128);
	const group = new GroupMessage({
		trackAlias: ALIAS,
		groupId: 3n,
		subGroupId: 0n,
		publisherPriority: 0,
		flags: { ...groupFlags(true), hasPriority: false },
	});
	await subscriber.handleGroup(group, new Reader(undefined, encodeObjects([0]), VERSION));
	expect(group.publisherPriority).toBe(128);
	track.close();
});

test("an info-only lookup waits for TRACK_STATUS_OK instead of abandoning", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const session = new NativeSession(pair.server, VERSION, true);
	const subscriber = new Subscriber({ session });
	const info = subscriber.consume(Path.from("room")).track("video").info();
	const peer = await nextStream(pair.client);
	expect(await peer.reader.u53()).toBe(TrackStatusRequest.id);
	await TrackStatusRequest.decode(peer.reader, VERSION);

	await peer.writer.u53(TrackStatusOk.id);
	await new TrackStatusOk({
		properties: { priority: 37 },
	}).encode(peer.writer, VERSION);
	expect((await info).priority).toBe(127 - 37);
});

// An open given up while it waits for the peer's stream credit leaves the line, so the stream
// that credit returns serves a live request instead of being reset.
test("an abandoned SUBSCRIBE gives up its wait for a stream", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const session = new NativeSession(pair.server, VERSION, true);
	const subscriber = new Subscriber({ session });
	const opening = Promise.withResolvers<AbortSignal | undefined>();
	const gaveUp = Promise.withResolvers<unknown>();
	const openBi = spyOn(session, "openBi").mockImplementation((options) => {
		const signal = options?.signal;
		opening.resolve(signal);
		signal?.addEventListener("abort", () => gaveUp.resolve(signal.reason), { once: true });
		return new Promise<Stream>((_, reject) => signal?.addEventListener("abort", () => reject(signal.reason)));
	});
	const broadcast = subscriber.consume(Path.from("room"));
	try {
		const track = broadcast.track("video").subscribe();
		const signal = await opening.promise;
		expect(signal?.aborted).toBe(false);
		track.close();
		expect(await gaveUp.promise).toBeInstanceOf(Error);
	} finally {
		openBi.mockRestore();
		broadcast.close();
		session.close();
	}
});

test("SUBSCRIBE_OK's largest is known before any group arrives", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const session = new NativeSession(pair.server, VERSION, true);
	const subscriber = new Subscriber({ session });
	const track = subscriber.consume(Path.from("room")).track("video").subscribe();
	const peer = await nextStream(pair.client);
	expect(await peer.reader.u53()).toBe(Subscribe.id);
	await Subscribe.decode(peer.reader, VERSION);

	await peer.writer.u53(SubscribeOk.id);
	await new SubscribeOk({
		trackAlias: ALIAS,
		largest: { groupId: 7n, objectId: 3n },
	}).encode(peer.writer, VERSION);
	// Only the group carries over, since Object IDs are not frame ordinals.
	expect(await track.largest()).toEqual({ group: 7n, frame: 0 });
	track.close();
});

// A relay serving this copy onward over lite-07 answers a range following the live edge only once
// the copy knows where the edge is, which SUBSCRIBE_OK says with its Largest or none.
test.each([
	["a Largest", { groupId: 7n, objectId: 3n }],
	["no Largest", undefined],
] as const)("SUBSCRIBE_OK with %s says where the live feed is", async (_, largest) => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const session = new NativeSession(pair.server, VERSION, true);
	const subscriber = new Subscriber({ session });
	const track = subscriber.consume(Path.from("room")).track("video").subscribe();
	try {
		const peer = await nextStream(pair.client);
		expect(await peer.reader.u53()).toBe(Subscribe.id);
		await Subscribe.decode(peer.reader, VERSION);
		await peer.writer.u53(SubscribeOk.id);
		await new SubscribeOk({ trackAlias: ALIAS, largest }).encode(peer.writer, VERSION);
		await track.info();
		expect(hooks.knowsEdge(track)).toBe(true);
	} finally {
		track.close();
		session.close();
	}
});

test.each(["acceptance", "refusal"])("returning demand preserves pending setup until %s", async (outcome) => {
	const clock = manual();
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const session = new NativeSession(pair.server, VERSION, true);
	const subscriber = new Subscriber({ session });
	const opening = spyOn(session, "openBi");
	const broadcast = subscriber.consume(Path.from("room"));
	const make = hooks.makeRequest;
	let returned: track.Subscriber | undefined;
	const resumed = Promise.withResolvers<void>();
	const waiting = Promise.withResolvers<void>();
	const unwanted = demandUtil.unwanted;
	const unwantedSpy = spyOn(demandUtil, "unwanted");
	const captured = spyOn(hooks, "makeRequest").mockImplementationOnce((options) => {
		const request = make(options);
		const demand = request.demand();
		let returnedOnce = false;
		unwantedSpy.mockImplementation(async (watched) => {
			if (watched !== demand) return unwanted(watched);
			if (returnedOnce) {
				waiting.resolve();
				return unwanted(demand);
			}
			returnedOnce = true;
			await unwanted(demand);
			const peek = demand.wanted.peek.bind(demand.wanted);
			// Return after the watcher checks demand, before its result crosses the
			// promise race to the setup continuation. No real-time sleeps are involved.
			const observed = spyOn(demand.wanted, "peek").mockImplementationOnce(() => {
				const used = peek();
				observed.mockRestore();
				queueMicrotask(() => {
					returned = broadcast.track("video").subscribe();
					resumed.resolve();
				});
				return used;
			});
		});
		return request;
	});
	const first = broadcast.track("video").subscribe();
	// Restore the ambient clock even if an injection promise outlives the test.
	onTestFinished(() => {
		captured.mockRestore();
		unwantedSpy.mockRestore();
		opening.mockRestore();
		first.close();
		returned?.close();
		broadcast.close();
		session.close();
	});
	const peer = await nextStream(pair.client);
	expect(await peer.reader.u53()).toBe(Subscribe.id);
	await Subscribe.decode(peer.reader, VERSION);
	await clock.advance(Duration.millis(6_000));
	first.close();
	await resumed.promise;
	if (!returned) throw new Error("demand did not return");
	// Observe the result immediately so a regression is reported as the wrong
	// result, not as an unhandled rejection while the peer writes its response.
	const info = returned.info().then(
		(value) => value,
		(error: unknown) => error,
	);
	expect(await Promise.race([waiting.promise.then(() => true), info.then(() => false)])).toBe(true);
	if (outcome === "acceptance") {
		await peer.writer.u53(SubscribeOk.id);
		await new SubscribeOk({ trackAlias: ALIAS }).encode(peer.writer, VERSION);
		expect(await info).toMatchObject({ priority: 127 - 128 });
		expect(returned.closed.peek()).toBeUndefined();
	} else {
		// No answer budget: an hour later the same setup still waits for the publisher.
		await clock.advance(Duration.millis(3_600_000));
		expect(returned.closed.peek()).toBeUndefined();
		await peer.writer.u53(RequestError.id);
		await new RequestError({ errorCode: 0x10, reasonPhrase: "not here" }).encode(peer.writer, VERSION);
		expect(await info).toBeInstanceOf(Error);
		expect(((await info) as Error).message).toContain("not here");
	}
	expect(opening).toHaveBeenCalledTimes(1);
});

test("setup abandonment closes before a queued viewer can attach", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const session = new NativeSession(pair.server, VERSION, true);
	const subscriber = new Subscriber({ session });
	const broadcast = subscriber.consume(Path.from("room"));
	const make = hooks.makeRequest;
	const resumed = Promise.withResolvers<track.Subscriber>();
	const unwanted = demandUtil.unwanted;
	const unwantedSpy = spyOn(demandUtil, "unwanted");
	const captured = spyOn(hooks, "makeRequest").mockImplementationOnce((options) => {
		const request = make(options);
		const demand = request.demand();
		unwantedSpy.mockImplementationOnce(async (watched) => {
			await unwanted(watched);
			const peek = demand.wanted.peek.bind(demand.wanted);
			let checks = 0;
			const observed = spyOn(demand.wanted, "peek").mockImplementation(() => {
				const used = peek();
				// The first check is the watcher; the second is the setup loop's
				// final check. A queued viewer must see that cancellation committed.
				if (++checks === 2) {
					observed.mockRestore();
					queueMicrotask(() => resumed.resolve(broadcast.track("video").subscribe()));
				}
				return used;
			});
		});
		return request;
	});
	const first = broadcast.track("video").subscribe();
	let returned: track.Subscriber | undefined;
	// Runner timeouts do not unwind an async test parked on the injection promise.
	onTestFinished(() => {
		captured.mockRestore();
		unwantedSpy.mockRestore();
		first.close();
		returned?.close();
		broadcast.close();
		session.close();
	});
	const peer = await nextStream(pair.client);
	expect(await peer.reader.u53()).toBe(Subscribe.id);
	await Subscribe.decode(peer.reader, VERSION);
	first.close();
	returned = await resumed.promise;
	const info = returned.info().then(
		(value) => value,
		(error: unknown) => error,
	);
	const next = await Promise.race([nextStream(pair.client), info]);
	expect(next).toBeInstanceOf(Stream);
	if (!(next instanceof Stream)) throw new Error("returning viewer did not get a new subscribe");
	expect(await next.reader.u53()).toBe(Subscribe.id);
	await Subscribe.decode(next.reader, VERSION);
	await next.writer.u53(SubscribeOk.id);
	await new SubscribeOk({ trackAlias: ALIAS }).encode(next.writer, VERSION);
	expect(await info).toMatchObject({ priority: 127 - 128 });
});

test("early group waits for SUBSCRIBE_OK priority before track acceptance", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const session = new NativeSession(pair.server, VERSION, true);
	const subscriber = new Subscriber({ session });
	const track = subscriber.consume(Path.from("room")).track("video").subscribe();
	const peer = await nextStream(pair.client);
	expect(await peer.reader.u53()).toBe(Subscribe.id);
	await Subscribe.decode(peer.reader, VERSION);

	const flags = { ...groupFlags(true), hasPriority: false };
	const group = new GroupMessage({ trackAlias: ALIAS, groupId: 3n, subGroupId: 0n, publisherPriority: 0, flags });
	const arriving = subscriber.handleGroup(group, new Reader(undefined, encodeObjects([0]), VERSION));
	const pending = await Promise.race([arriving.then(() => false), Promise.resolve(true)]);
	expect(pending).toBe(true);

	await peer.writer.u53(SubscribeOk.id);
	await new SubscribeOk({
		trackAlias: ALIAS,
		properties: { priority: 37 },
	}).encode(peer.writer, VERSION);
	await arriving;
	expect((await track.info()).priority).toBe(127 - 37);
	expect(group.publisherPriority).toBe(37);
	const ordered = track.ordered();
	expect((await ordered.nextGroup())?.start).toBe(3n);
	const explicit = new GroupMessage({
		trackAlias: ALIAS,
		groupId: 4n,
		subGroupId: 0n,
		publisherPriority: 9,
		flags: groupFlags(true),
	});
	await subscriber.handleGroup(explicit, new Reader(undefined, encodeObjects([0]), VERSION));
	expect(explicit.publisherPriority).toBe(9);
	expect((await track.info()).priority).toBe(127 - 37);
	expect((await ordered.nextGroup())?.start).toBe(4n);
	ordered.close();
	track.close();
});

test.each([Version.DRAFT_18, Version.DRAFT_20, Version.DRAFT_22, Version.DRAFT_23])(
	"an absolute prefix survives an answer behind its first burst (%s)",
	async (version) => {
		const pair = createMockTransportPair(ALPN.DRAFT_18);
		const subscriber = new Subscriber({ session: new NativeSession(pair.server, version, true) });
		const consumer = subscriber
			.consume(Path.from("room"))
			.track("video")
			.subscribe(
				withMax({
					...track.Subscription.default(),
					ranges: [{ start: 1n }],
					order: "ascending",
					delay: { max: null },
				}),
			);
		const peer = await nextStream(pair.client, version);
		try {
			expect(await peer.reader.u53()).toBe(Subscribe.id);
			expect((await Subscribe.decode(peer.reader, version)).filter).toEqual({
				kind: "absolute",
				startGroup: 1n,
				startObject: 0n,
			});
			const arrivals = [1n, 2n].map((groupId) =>
				subscriber.handleGroup(
					new GroupMessage({
						trackAlias: ALIAS,
						groupId,
						subGroupId: 0n,
						publisherPriority: 0,
						flags: groupFlags(true),
					}),
					new Reader(undefined, encodeObjects([0, 0]), version),
				),
			);
			await peer.writer.u53(SubscribeOk.id);
			await new SubscribeOk({ trackAlias: ALIAS, largest: { groupId: 2n, objectId: 1n } }).encode(
				peer.writer,
				version,
			);
			await Promise.all(arrivals);
			const ordered = consumer.ordered();
			try {
				for (const key of [1n, 2n]) {
					const group = await ordered.nextGroup();
					expect(group?.start).toBe(key);
					if (!group) throw new Error("missing prefix group");
					expect(await group.readFrame().then(frameText)).toBe("object 0");
					expect(await group.readFrame().then(frameText)).toBe("object 0");
					expect(await group.readFrame().then(frameText)).toBeUndefined();
				}
			} finally {
				ordered.close();
			}
		} finally {
			peer.close();
			consumer.close();
		}
	},
);

// A range from the oldest group asks the same as one from time 0, so a publisher that answers
// the FETCH delivers the backlog it holds.
test.each(
	[Version.DRAFT_18, Version.DRAFT_20, Version.DRAFT_22, Version.DRAFT_23].flatMap((version) =>
		(
			[
				["time 0", { start: 0n }],
				["the oldest group", {}],
			] as const satisfies readonly (readonly [string, track.Range])[]
		).map(([name, range]) => [name, version, range as track.Range] as const),
	),
)(
	"a start of group 0 joins live with no filter and fetches the groups below Largest (from %s, draft %d)",
	async (_name, version, range) => {
		const pair = createMockTransportPair(ALPN.DRAFT_18);
		const subscriber = new Subscriber({ session: new NativeSession(pair.server, version, true) });
		const consumer = subscriber
			.consume(Path.from("room"))
			.track("video")
			.subscribe(everyRange({ ...track.Subscription.default(), ranges: [range] }, { order: "ascending" }));
		const peer = await nextStream(pair.client, version);
		const ordered = consumer.ordered();
		let fetch: Stream | undefined;
		try {
			expect(await peer.reader.u53()).toBe(Subscribe.id);
			const msg = await Subscribe.decode(peer.reader, version);
			expect(msg.filter).toEqual({ kind: "unfiltered" });
			expect(msg.fill).toBeUndefined();
			await peer.writer.u53(SubscribeOk.id);
			await new SubscribeOk({ trackAlias: ALIAS, largest: { groupId: 2n, objectId: 1n } }).encode(
				peer.writer,
				version,
			);
			// Our publisher serves the filterless join from the start of the latest group.
			await subscriber.handleGroup(
				new GroupMessage({
					trackAlias: ALIAS,
					groupId: 2n,
					subGroupId: 0n,
					publisherPriority: 0,
					flags: groupFlags(true),
				}),
				new Reader(undefined, encodeObjects([0, 0]), version),
			);
			// The reader waits on group 0, which only a FETCH can bring.
			void ordered.nextGroup().catch(() => {});
			fetch = await nextStream(pair.client, version);
			expect(await fetch.reader.u53()).toBe(Fetch.id);
			const { type } = await Fetch.decode(fetch.reader, version);
			// One range for groups 0 and 1, below the live group 2.
			if (type.kind === "standalone") {
				expect(version).toBe(Version.DRAFT_18);
				expect([type.start, type.end.group]).toEqual([{ group: 0n, object: 0n }, 1n]);
			} else {
				expect(type).toMatchObject({
					kind: "filtered",
					filter: { kind: "absolute", startGroup: 0n, startObject: 0n, endGroup: 1n },
				});
			}
		} finally {
			ordered.close();
			fetch?.close();
			peer.close();
			consumer.close();
		}
	},
);

// No update re-asks a live join's range, so a reader from the oldest group joining it later reaches
// the backlog through the copy's fills.
test.each([Version.DRAFT_18, Version.DRAFT_20, Version.DRAFT_22])(
	"a reader from the oldest group joining a live copy fetches the groups below Largest (draft %d)",
	async (version) => {
		const pair = createMockTransportPair(ALPN.DRAFT_18);
		const subscriber = new Subscriber({ session: new NativeSession(pair.server, version, true) });
		const video = subscriber.consume(Path.from("room")).track("video");
		const live = video.subscribe(
			withMax({ ...track.Subscription.default(), ranges: [{ start: { live: Duration.ZERO } }] }),
		);
		const peer = await nextStream(pair.client, version);
		let oldest: track.Subscriber | undefined;
		let fetch: Stream | undefined;
		try {
			expect(await peer.reader.u53()).toBe(Subscribe.id);
			const msg = await Subscribe.decode(peer.reader, version);
			expect(msg.filter).toEqual({ kind: "nextObject" });
			await peer.writer.u53(SubscribeOk.id);
			await new SubscribeOk({ trackAlias: ALIAS, largest: { groupId: 2n, objectId: 1n } }).encode(
				peer.writer,
				version,
			);
			await subscriber.handleGroup(
				new GroupMessage({
					trackAlias: ALIAS,
					groupId: 3n,
					subGroupId: 0n,
					publisherPriority: 0,
					flags: groupFlags(true),
				}),
				new Reader(undefined, encodeObjects([0, 0]), version),
			);
			// Draft 18 fetched the live group's head; any other stream is the backlog's.
			if (version === Version.DRAFT_18) {
				const head = await nextStream(pair.client, version);
				expect(await head.reader.u53()).toBe(Fetch.id);
				await Fetch.decode(head.reader, version);
				await head.writer.u53(RequestError.id);
				await new RequestError({ errorCode: 0x4, reasonPhrase: "no head" }).encode(head.writer, version);
			}
			oldest = video.subscribe({
				...track.Subscription.default(),
				ranges: [{}],
			});
			// The live group is held already; the next read misses the ones below it.
			expect((await oldest.recvGroup())?.start).toBe(3n);
			void oldest.recvGroup().catch(() => {});
			fetch = await nextStream(pair.client, version);
			expect(await fetch.reader.u53()).toBe(Fetch.id);
			const { type } = await Fetch.decode(fetch.reader, version);
			// One range for groups 0 and 1, below the live join at group 2.
			if (type.kind === "standalone") {
				expect(version).toBe(Version.DRAFT_18);
				expect([type.start, type.end.group]).toEqual([{ group: 0n, object: 0n }, 1n]);
			} else {
				expect(type).toMatchObject({
					kind: "filtered",
					filter: { kind: "absolute", startGroup: 0n, startObject: 0n, endGroup: 1n },
				});
			}
		} finally {
			fetch?.close();
			oldest?.close();
			peer.close();
			live.close();
		}
	},
);

// SUBSCRIBE_UPDATE carries no range here, so a finite end would hold the upstream copy short
// once another reader widens the track's demand.
test("a bounded subscription asks upstream from its start without an end", async () => {
	const version = Version.DRAFT_22;
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const subscriber = new Subscriber({ session: new NativeSession(pair.server, version, true) });
	const consumer = subscriber
		.consume(Path.from("room"))
		.track("video")
		.subscribe(
			withMax({
				...track.Subscription.default(),
				ranges: [{ start: 4n, end: 9n }],
				order: "ascending",
				delay: { max: null },
			}),
		);
	// The range reaches past the live edge TRACK_STATUS names, so it subscribes.
	const status = await nextStream(pair.client, version);
	expect(await status.reader.u53()).toBe(TrackStatusRequest.id);
	await TrackStatusRequest.decode(status.reader, version);
	await status.writer.u53(TrackStatusOk.id);
	await new TrackStatusOk({ largest: { groupId: 5n, objectId: 0n } }).encode(status.writer, version);
	const peer = await nextStream(pair.client, version);
	try {
		expect(await peer.reader.u53()).toBe(Subscribe.id);
		const { filter } = await Subscribe.decode(peer.reader, version);
		expect(filter).toEqual({ kind: "absolute", startGroup: 4n, startObject: 0n, endGroup: undefined });
	} finally {
		peer.close();
		status.close();
		consumer.close();
	}
});

/**
 * A group is the unit an application resyncs on, so one served from partway through is
 * unusable: the objects on the stream do not decode without the head the filter excluded,
 * and moq-lite cannot represent the hole at all. Delivering it would pass the group's sixth
 * frame off as the keyframe it opens with, so the group is dropped and the track resumes at
 * the next one. Our own publisher never opens such a stream; a draft-22 peer may.
 */
test("a group served from partway through is dropped", async () => {
	const { subscriber, track } = await subscribeTrack();

	// FIRST_OBJECT clear, and the first object's delta is its absolute id.
	const flags = groupFlags(false);
	const header = new GroupMessage({ trackAlias: ALIAS, groupId: 3n, subGroupId: 0n, publisherPriority: 0, flags });
	await subscriber.handleGroup(header, new Reader(undefined, encodeObjects([5, 0, 0]), VERSION));

	// The next group is served whole, and it is the one the track delivers.
	const whole = groupFlags(true);
	await subscriber.handleGroup(
		new GroupMessage({ trackAlias: ALIAS, groupId: 4n, subGroupId: 0n, publisherPriority: 0, flags: whole }),
		new Reader(undefined, encodeObjects([0, 0]), VERSION),
	);

	const group = await track.ordered().nextGroup();
	expect(group?.start).toBe(4n);

	track.close();
});

/**
 * The first Object ID is absolute whatever FIRST_OBJECT says, and IDs start at 0, so a
 * draft-18 stream that leaves the bit clear and starts at object 0 is the whole group.
 * The publisher is out of spec on the bit, not missing a head.
 */
test("a clear FIRST_OBJECT at object 0 is the whole group", async () => {
	const { subscriber, track } = await subscribeTrack();

	const flags = groupFlags(false);
	await subscriber.handleGroup(
		new GroupMessage({ trackAlias: ALIAS, groupId: 3n, subGroupId: 0n, publisherPriority: 0, flags }),
		new Reader(undefined, encodeObjects([0, 0]), VERSION),
	);

	const group = await track.ordered().nextGroup();
	expect(group?.start).toBe(3n);
	if (!group) return;
	expect(await group.readFrame().then(frameText)).toBe("object 0");
	expect(group.frameCount).toBe(2);

	track.close();
});

/**
 * The END_OF_GROUP header bit only lets a FIN imply the group's end, so an explicit
 * END_OF_GROUP status on the same stream ends the group there rather than failing it.
 */
test("an END_OF_GROUP status on a marked stream finishes the group", async () => {
	const { subscriber, track } = await subscribeTrack();

	const flags = groupFlags(true);
	expect(flags.hasEnd).toBe(true);
	// Objects 0..4, then object 5 as a zero-length END_OF_GROUP (0x3) status.
	const objects = new Uint8Array([...encodeObjects([0, 0, 0, 0, 0]), 0, 0, 0x3]);
	await subscriber.handleGroup(
		new GroupMessage({ trackAlias: ALIAS, groupId: 3n, subGroupId: 0n, publisherPriority: 0, flags }),
		new Reader(undefined, objects, VERSION),
	);

	const group = await track.ordered().nextGroup();
	expect(group?.start).toBe(3n);
	if (!group) return;
	for (let i = 0; i < 5; i++) {
		expect(await group.readFrame().then(frameText)).toBe("object 0");
	}
	expect(await group.readFrame()).toBeUndefined();
	expect(await group.closed).toBeNull();

	track.close();
});

/**
 * Only the stream's end may follow an END_OF_GROUP or END_OF_TRACK status: an object past
 * the final one makes the track malformed, rather than ending it or its group clean.
 * Matches the Rust rule.
 */
test.each([
	["END_OF_GROUP", [0], 0x3],
	["END_OF_TRACK", [0], 0x4],
	["a standalone END_OF_TRACK", [], 0x4],
])("an object after %s is malformed", async (_, objects, status) => {
	const { subscriber, track } = await subscribeTrack();

	// The objects, the zero-length status object, then one more object.
	const bytes = new Uint8Array([...encodeObjects(objects), 0, 0, status, ...encodeObjects([0])]);
	const reader = new Reader(undefined, bytes, VERSION);
	const stop = spyOn(reader, "stop");
	await subscriber.handleGroup(
		new GroupMessage({
			trackAlias: ALIAS,
			groupId: 3n,
			subGroupId: 0n,
			publisherPriority: 0,
			flags: groupFlags(true),
		}),
		reader,
	);

	expect(stop).toHaveBeenCalledTimes(1);
	const err = stop.mock.calls[0][0];
	expect(err).toBeInstanceOf(StreamError);
	expect((err as StreamError).code).toBe(StreamCode.MalformedTrack);
	expect(track.closed.peek()).toBe(err as StreamError);
	stop.mockRestore();
});

/**
 * A clear FIRST_OBJECT whose first ID is not 0 still has a hole at the front, so the
 * stream is dropped and the track resumes at the next group.
 */
test("a clear FIRST_OBJECT past object 0 is dropped", async () => {
	const { subscriber, track } = await subscribeTrack();

	const flags = groupFlags(false);
	await subscriber.handleGroup(
		new GroupMessage({ trackAlias: ALIAS, groupId: 3n, subGroupId: 0n, publisherPriority: 0, flags }),
		new Reader(undefined, encodeObjects([3]), VERSION),
	);

	const whole = groupFlags(true);
	await subscriber.handleGroup(
		new GroupMessage({ trackAlias: ALIAS, groupId: 4n, subGroupId: 0n, publisherPriority: 0, flags: whole }),
		new Reader(undefined, encodeObjects([0]), VERSION),
	);

	const group = await track.ordered().nextGroup();
	expect(group?.start).toBe(4n);

	track.close();
});

/**
 * A header-only stream with FIRST_OBJECT clear carries none of its group, so it is dropped
 * like any headless stream. With the bit set, the same stream is an
 * empty group. Matches the Rust rule.
 */
test.each([
	[VERSION, false, [4]],
	[VERSION, true, [4, 3]],
])("draft %s with FIRST_OBJECT=%s: a header-only stream delivers %p", async (version, firstObject, expected) => {
	// A budget, so the empty group outlives its successor's arrival.
	const { subscriber, track } = await subscribeTrack({
		version,
		subscription: withMax({ delay: { max: Duration.millis(60_000) } }),
	});

	await subscriber.handleGroup(
		new GroupMessage({
			trackAlias: ALIAS,
			groupId: 3n,
			subGroupId: 0n,
			publisherPriority: 0,
			flags: groupFlags(firstObject),
		}),
		new Reader(undefined, new Uint8Array(), version),
	);
	await subscriber.handleGroup(
		new GroupMessage({
			trackAlias: ALIAS,
			groupId: 4n,
			subGroupId: 0n,
			publisherPriority: 0,
			flags: groupFlags(true),
		}),
		new Reader(undefined, encodeObjects([0]), version),
	);

	// This tests stream framing, independent of gaps below these groups. An ordered
	// subscription with this budget would wait for the unreceived groups 0..2.
	for (const key of expected) expect((await track.recvGroup())?.start).toBe(BigInt(key));
	track.close();
});

/**
 * FIRST_OBJECT is the publisher's claim, and the object ids are what actually happened. A
 * peer that sets the bit and then starts at object 5 is contradicting itself, so the group
 * is aborted rather than delivered with a hole the header said was not there.
 */
test("a group that claims its first object must start at zero", async () => {
	const { subscriber, track } = await subscribeTrack();

	const flags = groupFlags(true);
	const header = new GroupMessage({ trackAlias: ALIAS, groupId: 3n, subGroupId: 0n, publisherPriority: 0, flags });
	const stream = new Reader(undefined, encodeObjects([5, 0, 0]), VERSION);
	const stop = spyOn(stream, "stop");
	await subscriber.handleGroup(header, stream);
	expect(stop).toHaveBeenCalledWith(expect.any(ObjectIdGap));
	expect(track.tryRecvGroup()).toBeUndefined();

	track.close();
});

for (const [name, firstObject, bytes] of [
	["the first object ID", false, []],
	["the first object", true, []],
	["the first payload after peeking object zero", false, [0]],
] as const) {
	test(`unsubscribing stops a subgroup stalled before ${name}`, async () => {
		const { subscriber, track } = await subscribeTrack();
		const opened = Promise.withResolvers<Tail>();
		const open = Tail.prototype.open;
		const opening = spyOn(Tail.prototype, "open").mockImplementation(function (this: Tail, key) {
			opened.resolve(this);
			return open.call(this, key);
		});
		const cancelled = jest.fn();
		let controller: ReadableStreamDefaultController<Uint8Array>;
		const readable = new ReadableStream<Uint8Array>({
			start(value) {
				controller = value;
			},
			cancel: cancelled,
		});
		const reader = new Reader(readable, new Uint8Array(bytes), VERSION);
		const header = new GroupMessage({
			trackAlias: ALIAS,
			groupId: 3n,
			subGroupId: 0n,
			publisherPriority: 0,
			flags: groupFlags(firstObject),
		});
		const handled = subscriber.handleGroup(header, reader);
		onTestFinished(async () => {
			track.close();
			if (cancelled.mock.calls.length === 0) controller.close();
			await handled;
			opening.mockRestore();
		});
		const tail = await opened.promise;
		track.close();
		await handled;
		expect(cancelled).toHaveBeenCalledTimes(1);
		// A completed handler must also release the live Tail entry, not just stop its reader.
		await tail.settle(() => true, new Once<null>());
	});
}

// The relay forwards a withdrawn route's END_OF_TRACK just as the viewer's own unsubscribe
// closes the track, so the marker lands on a track that already ended. The track is gone, not
// the publisher wrong, so the session stays up for the route that replaces it.
test("an END_OF_TRACK after the track closed locally leaves the session open", async () => {
	const { subscriber, track, pair } = await subscribeTrack();
	const close = spyOn(pair.server, "close");
	const opened = Promise.withResolvers<void>();
	const open = Tail.prototype.open;
	const opening = spyOn(Tail.prototype, "open").mockImplementation(function (this: Tail, key) {
		opened.resolve();
		return open.call(this, key);
	});
	const ended = Promise.withResolvers<void>();
	// Restored even when an assertion or a wait below fails, so no other test runs through the spies.
	onTestFinished(() => {
		ended.resolve();
		opening.mockRestore();
		close.mockRestore();
	});
	// A standalone END_OF_TRACK at object 0, whose stream has not ended yet.
	const readable = new ReadableStream<Uint8Array>({
		start(controller) {
			controller.enqueue(new Uint8Array([0, 0, 4]));
			void ended.promise.then(() => controller.close());
		},
	});
	const reader = new Reader(readable, undefined, VERSION);
	const handled = subscriber.handleGroup(
		new GroupMessage({
			trackAlias: ALIAS,
			groupId: 3n,
			subGroupId: 0n,
			publisherPriority: 0,
			flags: groupFlags(true),
		}),
		reader,
	);
	await opened.promise;
	// Let the handler decode the marker and wait for its stream to end.
	for (let i = 0; i < 10; i++) await yieldNow();
	track.close();
	await handled;

	expect(close).not.toHaveBeenCalled();
});

test("every object in a chunk reaches the reader before it wakes", async () => {
	const { subscriber, track } = await subscribeTrack();

	const header = new GroupMessage({
		trackAlias: ALIAS,
		groupId: 3n,
		subGroupId: 0n,
		publisherPriority: 0,
		flags: groupFlags(true),
	});
	const objects = encodeObjects(Array.from({ length: 10 }, () => 0));
	const readable = new ReadableStream<Uint8Array>({
		start(controller) {
			controller.enqueue(objects);
			controller.close();
		},
	});
	const handled = subscriber.handleGroup(header, new Reader(readable, undefined, VERSION));

	const group = await track.ordered().nextGroup();
	if (!group) throw new Error("no group");
	expect(await group.readFrame().then(frameText)).toBe("object 0");
	expect(group.frameCount).toBe(10);

	await handled;
	track.close();
});

test("local readers filter hidden unsolicited namespaces from a legacy peer", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const subscriber = new Subscriber({ session: new NativeSession(pair.server, VERSION, true) });
	const plain = subscriber.wireRoutes();
	const opted = subscriber.wireRoutes(undefined, { hidden: true });
	const handlers: Promise<void>[] = [];
	const streams: Stream[] = [];
	for (const path of [".stats/node", "visible"]) {
		const stream = await Stream.open(pair.server, { version: VERSION });
		streams.push(stream);
		handlers.push(
			subscriber.runPublishNamespace(
				new PublishNamespace({ requestId: 0n, trackNamespace: Path.from(path) }),
				stream,
			),
		);
	}
	expect((await plain.next())?.prefix).toBe(Path.from("visible"));
	expect((await opted.next())?.prefix).toBe(Path.from(".stats/node"));
	expect((await opted.next())?.prefix).toBe(Path.from("visible"));
	for (const stream of streams) stream.close();
	plain.close();
	opted.close();
	await Promise.all(handlers);
});

test("object extension limit accepts 64 KiB and stops one byte over before reading", async () => {
	for (const size of [65536, 65537]) {
		for (const first of [true, false]) {
			const { subscriber, track } = await subscribeTrack();
			const bytes = new Uint8Array((first ? 0 : 4) + 4 + (size === 65536 ? size + 2 : 0));
			let offset = 0;
			if (!first) {
				bytes.set([0, 0, 1, 42]);
				offset = 4;
			}
			// Object delta zero followed by a three-byte leading-ones varint length.
			bytes.set([0, 0xc1, 0, size - 65536], offset);
			if (size === 65536) bytes.set([1, 42], bytes.length - 2);
			const reader = new Reader(undefined, bytes, VERSION);
			const stop = spyOn(reader, "stop");
			const header = new GroupMessage({
				trackAlias: ALIAS,
				groupId: 3n,
				subGroupId: 0n,
				publisherPriority: 0,
				flags: { ...groupFlags(true), hasExtensions: true },
			});
			await subscriber.handleGroup(header, reader);
			if (size === 65536) {
				expect(stop.mock.calls).toEqual([]);
				const group = await track.ordered().nextGroup();
				expect(group?.frameCount).toBe(first ? 1 : 2);
				expect(await group?.readFrame().then(frameText)).toBe("*");
			} else {
				expect(stop).toHaveBeenCalledTimes(1);
				const err = stop.mock.calls[0][0];
				expect(err).toBeInstanceOf(StreamError);
				expect((err as StreamError).code).toBe(StreamCode.MalformedTrack);
			}
			stop.mockRestore();
			track.close();
		}
	}
});

test("a more specific unnamed announcement replaces the consumed source", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const subscriber = new Subscriber({ session: new NativeSession(pair.server, VERSION, true) });
	const announced = subscriber.wireRoutes();
	await acceptSubscribeNamespace(pair.client);
	const pool = Path.from("pool");
	const job = Path.from("pool/job");
	const broadStream = await Stream.open(pair.server, { version: VERSION });
	const broad = subscriber.runPublishNamespace(
		new PublishNamespace({ requestId: 0n, trackNamespace: pool }),
		broadStream,
	);
	await announced.next();
	const broadPeer = await nextStream(pair.client);
	await broadPeer.reader.u53();
	await RequestOk.decode(broadPeer.reader, VERSION);
	const held = subscriber.consume(job);
	const specificStream = await Stream.open(pair.server, { version: VERSION });
	const specific = subscriber.runPublishNamespace(
		new PublishNamespace({ requestId: 2n, trackNamespace: job }),
		specificStream,
	);
	await announced.next();
	const specificPeer = await nextStream(pair.client);
	await specificPeer.reader.u53();
	await RequestOk.decode(specificPeer.reader, VERSION);
	const fresh = subscriber.consume(job);
	expect(fresh.closed).not.toBe(held.closed);
	expect(held.closed.peek()).toBeUndefined();
	specificPeer.close();
	await specific;
	await announced.next();
	const fallback = subscriber.consume(job);
	expect(fallback.closed).toBe(held.closed);
	broadPeer.close();
	await broad;
	for (const consumer of [held, fresh, fallback]) consumer.close();
	announced.close();
});

for (const version of [Version.DRAFT_18, Version.DRAFT_20, Version.DRAFT_22, Version.DRAFT_23]) {
	test(`status zero without the end bit delivers an empty object and continues (${version})`, async () => {
		const { subscriber, track } = await subscribeTrack({ version });
		onTestFinished(() => track.close());
		const message = new GroupMessage({
			trackAlias: ALIAS,
			groupId: 0n,
			subGroupId: 0n,
			publisherPriority: 0,
			flags: { ...groupFlags(true), hasEnd: false },
		});
		// Empty normal object, a nonempty successor, then explicit group end.
		await subscriber.handleGroup(
			message,
			new Reader(undefined, new Uint8Array([0, 0, 0, 0, 1, 42, 0, 0, 3]), version),
		);
		const group = await track.ordered().nextGroup();
		expect((await group?.readFrame())?.payload).toEqual(new Uint8Array());
		expect((await group?.readFrame())?.payload).toEqual(new Uint8Array([42]));
		expect(await group?.readFrame()).toBeUndefined();
	});
}

/**
 * A request on another stream can overtake a cancel, so a peer that refuses overlapping
 * requests (PREFIX_OVERLAP) would see the broader one beside the narrower one it replaces.
 * It goes out only once the peer has ended the narrower one's stream.
 */
test("a request overlapping one on its way out waits for the peer to end it", async () => {
	const version = Version.DRAFT_22;
	const pair = createMockTransportPair(ALPN.DRAFT_22);
	const session = new NativeSession(pair.server, version, true);
	const subscriber = new Subscriber({ session });

	const narrow = subscriber.wireRoutes(Path.from("a/b"));
	const stream = await acceptSubscribeNamespace(pair.client, version);
	await inlineNamespace(stream, Path.from("x"), undefined, version);
	expect(await narrow.next()).toMatchObject({ prefix: Path.from("a/b/x"), kind: "start" });

	// A request still open is no blocker, and hears the narrower one's route go at once.
	const watcher = subscriber.wireRoutes(Path.from("a/b"));
	const watching = await acceptSubscribeNamespace(pair.client, version);
	expect(await watcher.next()).toMatchObject({ prefix: Path.from("a/b/x"), kind: "start" });
	narrow.close();
	const broad = subscriber.wireRoutes(Path.from("a"));
	expect(await watcher.next()).toMatchObject({ prefix: Path.from("a/b/x"), kind: "offline" });

	// Draft 22 cancels with a reset, and the broader request waits on the peer's half.
	expect(stream.reader.done()).rejects.toMatchObject({ code: StreamCode.Cancel });
	const incoming = pair.client.incomingBidirectionalStreams.getReader();
	let sent = false;
	const opened = incoming.read().then((next) => {
		sent = true;
		return next;
	});

	// The closed reader is still registered meanwhile, and hears nothing more.
	await inlineNamespace(watching, Path.from("y"), undefined, version);
	expect(await watcher.next()).toMatchObject({ prefix: Path.from("a/b/y"), kind: "start" });
	expect(sent).toBe(false);

	stream.writer.close();
	const next = await opened;
	incoming.releaseLock();
	if (next.done) throw new Error("the broader SUBSCRIBE_NAMESPACE never went out");
	const asked = new Stream({ readable: next.value.readable, writable: next.value.writable, version });
	await asked.reader.u53();
	expect((await SubscribeNamespace.decode(asked.reader, version)).namespace).toBe(Path.from("a"));

	watcher.close();
	broad.close();
	session.close();
});

/** Answer the next SUBSCRIBE_NAMESPACE with REQUEST_OK, carrying `activeCount` when given. */
async function answerCounted(transport: WebTransport, activeCount: number | undefined): Promise<Stream> {
	const stream = await nextStream(transport);
	await stream.reader.u53();
	await SubscribeNamespace.decode(stream.reader, VERSION);
	const parameters = new Parameters();
	parameters.activeCount = activeCount;
	await stream.writer.u53(RequestOk.id);
	await new RequestOk({ parameters }).encode(stream.writer, VERSION);
	return stream;
}

/** The session closes with PROTOCOL_VIOLATION, not a clean code. */
async function violationClosed(pair: ReturnType<typeof createMockTransportPair>) {
	expect((await pair.server.closed).closeCode).toBe(new ProtocolViolation("").code);
}

const yieldTask = () => yieldNow();

/** MoQ Active Count: the consumer syncs once the counted NAMESPACEs are read. */
test("counted NAMESPACEs sync", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const session = new NativeSession(pair.server, VERSION, true);
	const subscriber = new Subscriber({ session });

	const announced = subscriber.wireRoutes();
	const subscription = await answerCounted(pair.client, 2);
	await inlineNamespace(subscription, Path.from("a"));
	expect(await announced.next()).toMatchObject({ prefix: Path.from("a"), kind: "start" });
	const b = announced.next();
	await yieldTask();
	expect(announced.synced.peek()).toBe(false);

	await inlineNamespace(subscription, Path.from("b"));
	expect(await b).toMatchObject({ prefix: Path.from("b"), kind: "start" });
	await yieldTask();
	// Still handling the last of them.
	expect(announced.synced.peek()).toBe(false);
	void announced.next();
	await yieldTask();
	expect(announced.synced.peek()).toBe(true);
	announced.close();
});

/** Without MoQ Active Count, REQUEST_OK is the best boundary there is. */
test("an uncounted answer syncs on the OK", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const session = new NativeSession(pair.server, VERSION, true);
	const subscriber = new Subscriber({ session });

	const announced = subscriber.wireRoutes();
	await yieldTask();
	expect(announced.synced.peek()).toBe(false);
	await acceptSubscribeNamespace(pair.client);
	await yieldTask();
	expect(announced.synced.peek()).toBe(true);
	announced.close();
});

/** A violation on a namespace subscription closes the session through its request, once. */
test("a namespace subscription closes the session once over a violation", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const session = new NativeSession(pair.server, VERSION, true);
	const subscriber = new Subscriber({ session, quic: pair.server });
	const warn = spyOn(console, "warn").mockImplementation(() => void 0);
	onTestFinished(() => warn.mockRestore());
	const close = spyOn(pair.server, "close");

	subscriber.wireRoutes();
	const subscription = await answerCounted(pair.client, undefined);
	// A NAMESPACE whose one field is empty, behind a two-byte length.
	await subscription.writer.u53(SubscribeNamespaceEntry.id);
	await subscription.writer.write(Uint8Array.of(0, 2, 1, 0));
	await violationClosed(pair);
	await yieldTask();
	expect(close.mock.calls.filter(([info]) => info?.closeCode !== undefined)).toHaveLength(1);
});

test("a subscriber budget is not sent on moq-transport", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const subscriber = new Subscriber({ session: new NativeSession(pair.server, VERSION, true) });
	const track = subscriber
		.consume(Path.from("room"))
		.track("video")
		.subscribe(withMax({ delay: { max: Duration.millis(250) } }));
	const peer = await nextStream(pair.client);
	expect(await peer.reader.u53()).toBe(Subscribe.id);
	// The publisher refuses a parameter it does not define, so decoding proves there is none.
	await Subscribe.decode(peer.reader, VERSION);
	await peer.writer.u53(SubscribeOk.id);
	await new SubscribeOk({ trackAlias: ALIAS }).encode(peer.writer, VERSION);
	await track.info();
	// Only the priority change is worth an update; the wider budget is not on the wire.
	const tolerant = track.fork(withMax({ delay: { max: Duration.millis(900) }, priority: 9 }));
	expect(await peer.reader.u53()).toBe(SubscribeUpdate.id);
	const update = await SubscribeUpdate.decode(peer.reader, VERSION);
	expect(update.parameters.vars.has(0x915c6n)).toBeFalse();
	expect(update.parameters.subscriberPriority).toBe(127 - 9);
	tolerant.close();
	track.close();
	peer.close();
});

function rotatedSubscriber() {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const handle = new Handle();
	const auth = new AuthSession({
		handle,
		requests: true,
		peerGrant: { publish: new Path.Prefixes(), subscribe: new Path.Prefixes() },
	});
	const held = new Held(handle, { url: new URL("https://example.com"), connection: "old" });
	held.update(["new"], true);
	const subscriber = new Subscriber({ session: new NativeSession(pair.server, VERSION, true), auth });
	return { pair, held, subscriber, auth };
}

test("a forwarded SUBSCRIBE refusal never answers a rotated credential", async () => {
	for (const errorCode of [0x1, 0x4, 0x5]) {
		const { pair, held, subscriber, auth } = rotatedSubscriber();
		const track = subscriber.consume(Path.from("room")).track("video").subscribe();
		const peer = await nextStream(pair.client);
		expect(await peer.reader.u53()).toBe(Subscribe.id);
		await Subscribe.decode(peer.reader, VERSION);
		expect(held.status("new")?.verdict).toBeUndefined();
		await peer.writer.u53(RequestError.id);
		await new RequestError({ errorCode, reasonPhrase: "refused" }).encode(peer.writer, VERSION);
		peer.writer.close();
		await track.closed;
		expect(held.status("new")?.verdict).toBeUndefined();
		track.close();
		auth.close();
	}
});

test("a namespace renewal refusal answers only the credential sent on the update", async () => {
	for (const [errorCode, code] of [
		[0x4, SessionCode.MalformedAuthToken],
		[0x5, SessionCode.Expired],
	] as const) {
		const { pair, held, subscriber, auth } = rotatedSubscriber();
		const announced = subscriber.wireRoutes();
		const peer = await acceptSubscribeNamespace(pair.client);
		held.update(["replacement"], true);
		expect(await peer.reader.u53()).toBe(SubscribeUpdate.id);
		const update = await SubscribeUpdate.decode(peer.reader, VERSION);
		expect(carried(update.parameters)).toBe("replacement");
		expect(held.status("replacement")?.verdict).toBeUndefined();
		await peer.writer.u53(RequestError.id);
		await new RequestError({ errorCode, reasonPhrase: "refused" }).encode(peer.writer, VERSION);
		peer.writer.close();
		await peer.reader.done();
		expect(held.status("replacement")?.verdict).toMatchObject({ code });
		announced.close();
		auth.close();
	}
});
