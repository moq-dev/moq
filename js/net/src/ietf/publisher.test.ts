import { expect, spyOn, test } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import type { Manual } from "@moq/clock/test";
import { Once, Signal } from "@moq/signals";
import type { Credential, Grant } from "../auth.ts";
import { Producer as BroadcastProducer } from "../broadcast.ts";
import { countReads } from "../claim.test-util.ts";
import { useManualClock } from "../clock.test-util.ts";
import { accept, connect } from "../connection/index.ts";
import { defined } from "../defined.test-util.ts";
import {
	error,
	fromTransport,
	ProtocolViolation,
	SessionCode,
	SessionError,
	StreamCode,
	Stream as StreamError,
	unauthorized,
} from "../error.ts";
import { type Hop, toHop } from "../hop.ts";
import * as Identity from "../identity.ts";
import { hooks } from "../internal.ts";
import { ALPN_07 } from "../lite/version.ts";
import { createMockTransportPair, SessionBroadcast, settlesWithin } from "../mock.ts";
import { Producer as OriginProducer } from "../origin.ts";
import * as Path from "../path.ts";
import { Front } from "../resume.ts";
import { Cursor, Reader, Stream, Writer } from "../stream.ts";
import { topPolicy } from "../subscription.test-util.ts";
import { Timescale, Timestamp } from "../time.ts";
import type { Producer as TrackProducer } from "../track.ts";
import { unwanted } from "../util/demand.ts";
import { liveMillis } from "../window.ts";
import { wireOf } from "../wire.ts";
import type * as Cluster from "./cluster.ts";
import { ObjectDatagram } from "./datagram.ts";
import { SubscribeRefused, toRequestCode } from "./error.ts";
import { Fetch, FetchHeader, FetchOk, type FetchType } from "./fetch.ts";
import * as Filter from "./filter.ts";
import { framed, unframed } from "./message.test-util.ts";
import { decodeObjectProperties, Frame, Group as GroupMessage } from "./object.ts";
import { Parameters } from "./parameters.ts";
import { toWire } from "./priority.ts";
import { PublishDone, PublishDoneStatus } from "./publish.ts";
import { PublishNamespace, PublishNamespaceUpdate } from "./publish_namespace.ts";
import { Publisher, trackProperties } from "./publisher.ts";
import { RequestError, RequestOk } from "./request.ts";
import { NativeSession, type Session } from "./session.ts";
import { GroupOrder, Subscribe, SubscribeOk, SubscribeUpdate } from "./subscribe.ts";
import { SubscribeNamespace, SubscribeNamespaceEntry, SubscribeNamespaceEntryDone } from "./subscribe_namespace.ts";
import { TrackStatusOk, TrackStatusRequest } from "./track.ts";
import { ALPN, type IetfVersion, Version } from "./version.ts";

const manual = useManualClock();

function publish(origin: OriginProducer, path: Path.Valid) {
	const broadcastRoute = origin.route(path);
	const broadcast = broadcastRoute.broadcast;
	return broadcast;
}

const VERSION = Version.DRAFT_18;

/** A session that negotiated MoQ Cluster alone. */
const CLUSTER = { cluster: true };

/** How long to wait for a stream before calling it absent, which is how a regression reports. */
const STREAM_WAIT = 1000;

/**
 * Whether `read` yields a stream once pending work has armed its timers and {@link STREAM_WAIT}
 * has passed on `clock`, which fires any retry that would open one.
 */
async function opens(read: Promise<{ done: boolean }>, clock: Manual): Promise<boolean> {
	let opened = false;
	read.then(
		(next) => {
			opened = !next.done;
		},
		() => {},
	);
	await clock.advance(Duration.ZERO);
	await clock.advance(Duration.millis(STREAM_WAIT));
	return opened;
}

/** Expect the publisher to open no bidirectional stream within {@link STREAM_WAIT} on `clock`. */
async function noStream(transport: WebTransport, clock: Manual): Promise<void> {
	const reader = transport.incomingBidirectionalStreams.getReader();
	try {
		expect(await opens(reader.read(), clock)).toBe(false);
	} finally {
		reader.releaseLock();
	}
}

/** Accept the next stream the publisher opens. */
async function nextStream(transport: WebTransport): Promise<Stream> {
	const reader =
		transport.incomingBidirectionalStreams.getReader() as ReadableStreamDefaultReader<WebTransportBidirectionalStream>;
	try {
		const next = await reader.read();
		if (next.done) throw new Error("the session ended before the publisher opened a stream");
		return new Stream({ readable: next.value.readable, writable: next.value.writable, version: VERSION });
	} finally {
		reader.releaseLock();
	}
}

/** Read one PUBLISH_NAMESPACE off a stream the publisher opened. */
async function readPublishNamespace(stream: Stream): Promise<Path.Valid> {
	const typeId = await stream.reader.u53();
	expect(typeId).toBe(PublishNamespace.id);

	const msg = await PublishNamespace.decode(stream.reader, VERSION);
	return msg.trackNamespace;
}

/** Answer a PUBLISH_NAMESPACE, which is what unblocks the announce loop. */
async function acceptPublishNamespace(stream: Stream): Promise<void> {
	await stream.writer.u53(RequestOk.id);
	await new RequestOk().encode(stream.writer, VERSION);
}

/**
 * Decline a PUBLISH_NAMESPACE, which the peer is allowed to do without ending the
 * session. The publisher resets the request as soon as it reads the type, which lands
 * back here as a write error once the refusal is already on the wire.
 *
 * `retryInterval` is what the peer says about coming back, in milliseconds: 0 asks not to
 * be offered the namespace again, and anything else is a minimum wait.
 */
async function declinePublishNamespace(stream: Stream, retryInterval = 1n): Promise<void> {
	try {
		await stream.writer.u53(RequestError.id);
		await new RequestError({
			// UNINTERESTED, draft-19 section 15.11.2.
			errorCode: 0x20,
			reasonPhrase: "no",
			retryInterval,
		}).encode(stream.writer, VERSION);
	} catch {
		// The publisher reset the request out from under us.
	}
}

/**
 * A publisher serving `origin`, which is what a session publishes from: the broadcasts
 * are the origin's, so a test publishes and unpublishes through it rather than the
 * publisher.
 */
function publisher(
	transport: WebTransport,
	{
		requiresSolicitation = false,
		session,
		cluster,
		grant,
		activeCount,
		auth,
		consume = (origin) => origin.consume(),
	}: {
		requiresSolicitation?: boolean;
		session?: Session;
		cluster?: Cluster.Hops;
		grant?: Signal<Grant | undefined>;
		activeCount?: boolean;
		auth?: Tokens;
		consume?: (origin: OriginProducer) => ReturnType<OriginProducer["consume"]>;
	} = {},
): { pub: Publisher; origin: OriginProducer } {
	const origin = new OriginProducer();
	const inner = session ?? new NativeSession(transport, VERSION, true);
	return {
		pub: new Publisher({
			quic: transport,
			session: inner,
			publish: consume(origin),
			requiresSolicitation,
			cluster,
			grant,
			activeCount,
			auth,
		}),
		origin,
	};
}

const IETF_VERSIONS = [Version.DRAFT_18, Version.DRAFT_20, Version.DRAFT_22, Version.DRAFT_23] as const;

/** A request stream recording what the publisher writes, with the requester's side under test control. */
function requestStream(version: IetfVersion) {
	let input!: ReadableStreamDefaultController<Uint8Array>;
	const written: number[] = [];
	const stream = new Stream({
		readable: new ReadableStream<Uint8Array>({
			start(c) {
				input = c;
			},
		}),
		writable: new WritableStream<Uint8Array>({
			write: (chunk) => {
				written.push(...chunk);
			},
		}),
		version,
	});
	return {
		stream,
		written,
		wire: () => new Reader(undefined, Uint8Array.from(written), version),
		send: (bytes: Uint8Array) => input.enqueue(bytes),
		cancel: () => input.error(new Error("request cancelled")),
		/** FIN the request's side: the requester has nothing more to send. */
		finish: () => input.close(),
		/**
		 * End the request as `version` cancels one: by FIN through draft 18, and by a reset
		 * after.
		 */
		withdraw: () => (version <= Version.DRAFT_18 ? input.close() : input.error(new Error("request cancelled"))),
	};
}

function trackStatus(namespace: string, propertiesWanted = true) {
	return new TrackStatusRequest({
		requestId: 7n,
		trackNamespace: Path.from(namespace),
		trackName: "video",
		propertiesWanted,
	});
}

/** The error code of the refusal on `wire`. */
async function refusalCode(wire: Reader, version: IetfVersion): Promise<number> {
	expect(await wire.u53()).toBe(RequestError.id);
	return (await RequestError.decode(wire, version)).errorCode;
}

// TRACK_STATUS gets what a SUBSCRIBE_OK would carry, as far as each draft's answer has room,
// without subscribing to the track. INCLUDE_PROPERTIES=0 empties the properties.
test("TRACK_STATUS is answered on every draft without subscribing", async () => {
	for (const version of IETF_VERSIONS) {
		// Draft 18 always requests properties. Later drafts can opt out.
		for (const wanted of version === Version.DRAFT_18 ? [true] : [true, false]) {
			const pair = createMockTransportPair(ALPNS[version]);
			const session = new NativeSession(pair.server, version, true);
			const { pub, origin } = publisher(pair.server, { session });
			const broadcast = publish(origin, Path.from("room"));
			const track = defined(
				broadcast.createTrack("video", {
					timescale: Timescale.MILLI,
					maxAge: Duration.millis(5000),
					priority: 2,
				}),
			);
			const group = hooks.createEmpty(track, 4n);
			group.writeFrame({ payload: new Uint8Array([1]), timestamp: Timestamp.fromMillis(0) });
			group.writeFrame({ payload: new Uint8Array([2]), timestamp: Timestamp.fromMillis(1) });
			const subscribed = spyOn(track, "subscribe");

			const { stream, wire } = requestStream(version);
			await pub.runTrackStatusRequest(trackStatus("room", wanted), stream);
			expect(subscribed).not.toHaveBeenCalled();

			const r = wire();
			expect(await r.u53()).toBe(TrackStatusOk.id);
			const ok = await TrackStatusOk.decode(r, version);
			expect(await r.done()).toBe(true);

			expect(ok.largest).toEqual({ groupId: 4n, objectId: 1n });
			const expected = !wanted
				? {}
				: {
						timescale: Timescale.MILLI,
						priority: toWire(2),
						groupOrder: GroupOrder.Descending,
					};
			expect(ok.properties).toEqual(expected);
			origin.close();
		}
	}
});

// A name with only a datagram track is answered from it, published here or relayed from a
// lite-07 upstream that answers the stream track's lookup with NOT_FOUND.
test("TRACK_STATUS answers a datagram-only name", async () => {
	for (const relayed of [false, true]) {
		using _clock = manual();
		const version = Version.DRAFT_22;
		const pair = createMockTransportPair(ALPNS[version]);
		const session = new NativeSession(pair.server, version, true);
		const { pub, origin } = publisher(pair.server, { session });
		const source = relayed ? new OriginProducer() : origin;
		const path = Path.from("room");
		const route = relayed ? source.route(path, { hidden: true }) : source.route(path);
		defined(route.broadcast.createDatagrams("video", { timescale: Timescale.MILLI, priority: 2 }));
		const cleanup: (() => Promise<void> | void)[] = [];
		if (relayed) {
			route.announce();
			const upstream = createMockTransportPair(ALPN_07);
			const url = new URL("https://localhost/room");
			const peers = await Promise.all([
				connect({ url, transport: upstream.client }),
				accept({ url, transport: upstream.server, publish: source.consume() }),
			]);
			const requests = origin.claim(path);
			const cursor = requests.requested();
			const routing = (async () => {
				for await (const request of cursor) request.serve(wireOf(peers[0]).consume(path));
			})();
			cleanup.push(async () => {
				requests.close();
				await routing;
				for (const peer of peers) await peer.close();
				source.close();
			});
		}
		try {
			const { stream, wire } = requestStream(version);
			await pub.runTrackStatusRequest(trackStatus("room"), stream);
			const r = wire();
			expect(await r.u53()).toBe(TrackStatusOk.id);
			const ok = await TrackStatusOk.decode(r, version);
			expect(ok.largest).toBeUndefined();
			expect(ok.properties.timescale).toBe(Timescale.MILLI);
			expect(ok.properties.priority).toBe(toWire(2));
		} finally {
			for (const step of cleanup) await step();
			origin.close();
		}
	}
});

// A session that cannot carry datagrams could not SUBSCRIBE to a datagram-only name, so its
// TRACK_STATUS keeps the stream track's refusal instead of advertising the datagram track.
test("TRACK_STATUS refuses a datagram-only name on a session without datagrams", async () => {
	const version = Version.DRAFT_22;
	const pair = createMockTransportPair(ALPNS[version], { datagrams: false });
	const session = new NativeSession(pair.server, version, true);
	const { pub, origin } = publisher(pair.server, { session });
	defined(origin.route(Path.from("room")).broadcast.createDatagrams("video", { timescale: Timescale.MILLI }));
	try {
		const { stream, wire } = requestStream(version);
		await pub.runTrackStatusRequest(trackStatus("room"), stream);
		expect(await refusalCode(wire(), version)).toBe(toRequestCode("does_not_exist", "track_status", version));
	} finally {
		origin.close();
	}
});

// A requester may FIN right after TRACK_STATUS, since nothing can follow it (moxygen does).
// That only ends its input, so the request is still answered, on draft 18 too.
test("TRACK_STATUS finished at once is answered on every draft", async () => {
	for (const version of IETF_VERSIONS) {
		const pair = createMockTransportPair(ALPNS[version]);
		const session = new NativeSession(pair.server, version, true);
		const { pub, origin } = publisher(pair.server, { session });
		const requests = origin.claim(Path.from("room")).requested();

		// The FIN arrives while the broadcast still resolves.
		const { stream, wire, finish } = requestStream(version);
		const task = pub.runTrackStatusRequest(trackStatus("room"), stream);
		const pending = (await requests.next()).value;
		if (!pending) throw new Error("no request for room");
		finish();
		const served = new BroadcastProducer();
		defined(served.createTrack("video"));
		pending.serve(served);
		await task;
		expect(await wire().u53()).toBe(TrackStatusOk.id);

		await requests.return?.();
		served.close();
		origin.close();
	}
});

// A track that has published nothing answers without LARGEST_OBJECT.
test("TRACK_STATUS for an empty track names no largest", async () => {
	const version = Version.DRAFT_22;
	const pair = createMockTransportPair(ALPNS[version]);
	const session = new NativeSession(pair.server, version, true);
	const { pub, origin } = publisher(pair.server, { session });
	defined(publish(origin, Path.from("room")).createTrack("video"));

	const { stream, wire } = requestStream(version);
	await pub.runTrackStatusRequest(trackStatus("room"), stream);
	const r = wire();
	expect(await r.u53()).toBe(TrackStatusOk.id);
	expect((await TrackStatusOk.decode(r, version)).largest).toBeUndefined();
	origin.close();
});

// Refused before anything resolves when the grant excludes the broadcast, and refused when
// the grant narrows while the broadcast resolves.
test("TRACK_STATUS outside the grant is refused on every draft", async () => {
	const nothing = (): Grant => ({ publish: new Path.Prefixes(), subscribe: new Path.Prefixes() });
	for (const version of IETF_VERSIONS) {
		const unauthorized = toRequestCode("unauthorized", "track_status", version);
		const pair = createMockTransportPair(ALPNS[version]);
		const session = new NativeSession(pair.server, version, true);
		const grant = new Signal<Grant | undefined>(nothing());
		const { pub, origin } = publisher(pair.server, { session, grant });
		const requests = origin.claim(Path.from("room")).requested();

		const outside = requestStream(version);
		await pub.runTrackStatusRequest(trackStatus("room"), outside.stream);
		expect(await refusalCode(outside.wire(), version)).toBe(unauthorized);

		// Granted, so it reaches the handler, which has not answered when the grant narrows.
		grant.set(undefined);
		const narrowed = requestStream(version);
		const task = pub.runTrackStatusRequest(trackStatus("room"), narrowed.stream);
		expect((await requests.next()).value?.path).toBe(Path.from("room"));
		grant.set(nothing());
		await task;
		expect(await refusalCode(narrowed.wire(), version)).toBe(unauthorized);

		await requests.return?.();
		origin.close();
	}
});

test("TRACK_STATUS for a missing broadcast or track is refused DOES_NOT_EXIST", async () => {
	for (const version of IETF_VERSIONS) {
		const missing = toRequestCode("does_not_exist", "track_status", version);
		const pair = createMockTransportPair(ALPNS[version]);
		const session = new NativeSession(pair.server, version, true);
		const { pub, origin } = publisher(pair.server, { session });

		const absent = requestStream(version);
		await pub.runTrackStatusRequest(trackStatus("absent"), absent.stream);
		expect(await refusalCode(absent.wire(), version)).toBe(missing);

		// A produced broadcast serves only the tracks it created.
		publish(origin, Path.from("room"));
		const untracked = requestStream(version);
		await pub.runTrackStatusRequest(trackStatus("room"), untracked.stream);
		expect(await refusalCode(untracked.wire(), version)).toBe(missing);
		origin.close();
	}
});

// A refused track invites a retry when asking again may pass, as in Rust, and asks the peer never
// to retry a verdict.
test("a TRACK_STATUS refusal that may pass invites a retry", async () => {
	for (const version of IETF_VERSIONS) {
		for (const [err, errorCode, retryInterval] of [
			[new StreamError(StreamCode.GoingAway, { message: "draining" }), 0x6, 1000n],
			[new SessionError(SessionCode.Internal), 0x0, 1000n],
			[new StreamError(StreamCode.NotFound, { message: "no video" }), 0x10, 0n],
			[new StreamError(StreamCode.Unauthorized), 0x1, 0n],
			[new StreamError(StreamCode.DeliveryTimeout), 0x2, 0n],
			[new StreamError(StreamCode.MalformedTrack), 0x12, 0n],
			[new SessionError(SessionCode.Unauthorized), 0x1, 0n],
			[new SessionError(SessionCode.Expired), 0x0, 1000n],
			[new SessionError(SessionCode.Timeout), 0x2, 0n],
			[new SessionError(SessionCode.Version), 0x3, 0n],
			[new SessionError(SessionCode.Unsupported), 0x3, 0n],
		] as const) {
			const pair = createMockTransportPair(ALPNS[version]);
			const session = new NativeSession(pair.server, version, true);
			const { pub, origin } = publisher(pair.server, { session });
			const requests = origin.claim(Path.from("room")).requested();

			const status = requestStream(version);
			const answering = pub.runTrackStatusRequest(trackStatus("room"), status.stream);
			const request = (await requests.next()).value;
			if (!request) throw new Error("no request for room");
			const served = new BroadcastProducer();
			const trackRequest = wireOf(served).requested();
			request.serve(served);
			(await trackRequest)?.reject(err);
			await answering;

			const wire = status.wire();
			expect(await wire.u53()).toBe(RequestError.id);
			const refused = await RequestError.decode(wire, version);
			expect([refused.errorCode, refused.retryInterval]).toEqual([errorCode, retryInterval]);
			await requests.return?.();
			served.close();
			origin.close();
		}
	}
});

// A relay refuses its reader with the code and Retry Interval its upstream's refusal asked for,
// where deriving an interval from the code would differ: DOES_NOT_EXIST derives "never retry",
// and GOING_AWAY derives a retry the upstream declined.
test("a relay forwards an upstream SUBSCRIBE refusal's retry interval", async () => {
	for (const version of IETF_VERSIONS) {
		for (const [errorCode, retryInterval, expected] of [
			[0x10, 5000n, 0x10],
			[0x6, 0n, 0x6],
			[0x5, 0n, 0x0],
			[0x4, 0n, 0x0],
		] as const) {
			const pair = createMockTransportPair(ALPNS[version]);
			const session = new NativeSession(pair.server, version, true);
			const { pub, origin } = publisher(pair.server, { session });
			const requests = origin.claim(Path.from("room")).requested();

			const reader = requestStream(version);
			const subscribing = pub.runSubscribe(
				new Subscribe({
					requestId: 7n,
					trackNamespace: Path.from("room"),
					trackName: "video",
					subscriberPriority: 0,
				}),
				reader.stream,
			);
			const request = (await requests.next()).value;
			if (!request) throw new Error("no request for room");
			const served = new BroadcastProducer();
			const trackRequest = wireOf(served).requested();
			request.serve(served);
			(await trackRequest)?.reject(new SubscribeRefused(errorCode, "upstream", retryInterval, version));
			await subscribing;

			const wire = reader.wire();
			expect(await wire.u53()).toBe(RequestError.id);
			const refused = await RequestError.decode(wire, version);
			expect([refused.errorCode, refused.retryInterval]).toEqual([expected, retryInterval]);
			await requests.return?.();
			served.close();
			origin.close();
		}
	}
});

// The requester leaving is owed nothing, and gives back the origin demand or the track
// lookup it held, whichever was still resolving.
test("a cancelled TRACK_STATUS releases its demand on every draft", async () => {
	for (const version of IETF_VERSIONS) {
		const pair = createMockTransportPair(ALPNS[version]);
		const session = new NativeSession(pair.server, version, true);
		const { pub, origin } = publisher(pair.server, { session });
		const requests = origin.claim(Path.from("room")).requested();

		// The broadcast is still resolving: its handler never answers.
		const early = requestStream(version);
		const resolving = pub.runTrackStatusRequest(trackStatus("room/early"), early.stream);
		const pending = (await requests.next()).value;
		expect(pending?.path).toBe(Path.from("room/early"));
		early.cancel();
		await resolving;
		expect(early.written).toEqual([]);
		// Withdrawn, so a late answer is closed rather than served.
		const answer = new SessionBroadcast();
		pending.serve(answer);
		expect(answer.closed.peek()).toBeNull();

		// The broadcast resolves, but its track is never answered.
		const late = requestStream(version);
		const looking = pub.runTrackStatusRequest(trackStatus("room/late"), late.stream);
		const request = (await requests.next()).value;
		if (!request) throw new Error("no request for room/late");
		const served = new BroadcastProducer();
		const trackRequest = wireOf(served).requested();
		request.serve(served);
		const track = await trackRequest;
		expect(track?.name).toBe("video");
		late.cancel();
		await looking;
		expect(late.written).toEqual([]);
		// The withdrawn lookup no longer holds the track, so the answer lets it go.
		const producer = track?.accept({ timescale: Timescale.MILLI });
		await producer?.closed;

		await requests.return?.();
		served.close();
		origin.close();
	}
});

// The requester leaving while a SUBSCRIBE's setup waits on a producer that never answers is
// owed nothing, and gives back the origin demand or the track it asked for at once.
test("a SUBSCRIBE withdrawn during setup releases its demand on every draft", async () => {
	const subscribe = (namespace: string) =>
		new Subscribe({
			requestId: 7n,
			trackNamespace: Path.from(namespace),
			trackName: "video",
			subscriberPriority: 0,
		});
	for (const version of IETF_VERSIONS) {
		const pair = createMockTransportPair(ALPNS[version]);
		const session = new NativeSession(pair.server, version, true);
		const { pub, origin } = publisher(pair.server, { session });
		const requests = origin.claim(Path.from("room")).requested();

		// The broadcast is still resolving: its handler never answers.
		const early = requestStream(version);
		const resolving = pub.runSubscribe(subscribe("room/early"), early.stream);
		const pending = (await requests.next()).value;
		expect(pending?.path).toBe(Path.from("room/early"));
		early.withdraw();
		await resolving;
		expect(early.written).toEqual([]);
		// Withdrawn, so a late answer is closed rather than served.
		const answer = new SessionBroadcast();
		if (pending) pending.serve(answer);
		expect(answer.closed.peek()).toBeNull();

		// The broadcast resolves, but its track is never answered.
		const late = requestStream(version);
		const subscribing = pub.runSubscribe(subscribe("room/late"), late.stream);
		const request = (await requests.next()).value;
		if (!request) throw new Error("no request for room/late");
		const served = new BroadcastProducer();
		const trackRequest = wireOf(served).requested();
		request.serve(served);
		const track = await trackRequest;
		if (!track) throw new Error("no request for video");
		expect(track.name).toBe("video");
		expect(track.demand().wanted.peek()).toBe(true);
		late.withdraw();
		await subscribing;
		expect(late.written).toEqual([]);
		await unwanted(track.demand());

		await requests.return?.();
		served.close();
		origin.close();
	}
});

// moq-transport states no Min Age, so a live SUBSCRIBE asks its track for a live join with none,
// before and after the edge resolves: the oldest or a time start would have an on-demand
// publisher, or a relay's route, replay what it retains. Mirrors the Rust
// `a_moq_transport_live_join_asks_the_route_for_no_backlog`.
test("a live SUBSCRIBE asks its track for a live join with no Min Age", async () => {
	for (const version of IETF_VERSIONS) {
		const fx = fixture(version);
		const client = await Stream.open(fx.pair.client, { version });
		const server = await Stream.accept(fx.pair.server, version);
		if (!server) throw new Error("publisher never accepted the subscribe stream");
		const accepted = (async () => {
			const request = await wireOf(fx.broadcast).requested();
			if (!request) throw new Error("no track was requested");
			const track = request.accept({ timescale: Timescale.MILLI });
			for (const key of [0n, 1n]) {
				const group = hooks.createEmpty(track, key);
				group.writeFrame({ payload: new Uint8Array([1]), timestamp: Timestamp.fromMillis(Number(key)) });
				group.finish();
			}
			return track;
		})();
		const serving = fx.pub.runSubscribe(
			new Subscribe({
				requestId: 0n,
				trackNamespace: Path.from("test"),
				trackName: "video",
				subscriberPriority: 128,
				filter: { kind: "nextObject" },
			}),
			server,
		);
		const asked = (track: TrackProducer) => {
			const subscription = track.subscription.peek();
			const range = subscription?.ranges?.[0];
			return { count: subscription?.ranges?.length, live: range && liveMillis(range), end: range?.end };
		};
		const live = { count: 1, live: 0, end: undefined };
		try {
			const track = await accepted;
			expect(asked(track)).toEqual(live);
			expect(await client.reader.u53()).toBe(SubscribeOk.id);
			const ok = await SubscribeOk.decode(client.reader, version);
			expect(ok.largest?.groupId).toBe(1n);
			expect(asked(track)).toEqual(live);
		} finally {
			client.close();
			fx.close();
			await serving.catch(() => {});
		}
	}
});

// A resume subscribes again as a new SUBSCRIBE does, so the requester leaving while the
// resumed track is never answered ends the request at once too.
test("a SUBSCRIBE withdrawn while resuming releases its demand", async () => {
	for (const version of IETF_VERSIONS) {
		const fx = fixture(version);
		const client = await Stream.open(fx.pair.client, { version });
		const server = await Stream.accept(fx.pair.server, version);
		if (!server) throw new Error("publisher never accepted the subscribe stream");
		const first = (async () => {
			const request = await wireOf(fx.broadcast).requested();
			if (!request) throw new Error("no track was requested");
			return request.accept({ timescale: Timescale.MILLI });
		})();
		const serving = fx.pub.runSubscribe(
			new Subscribe({
				requestId: 0n,
				trackNamespace: Path.from("test"),
				trackName: "video",
				subscriberPriority: 128,
				forward: false,
			}),
			server,
		);
		try {
			expect(await client.reader.u53()).toBe(SubscribeOk.id);
			await SubscribeOk.decode(client.reader, version);
			const track = await first;
			while (track.subscription.peek() !== undefined) await track.subscription.changed();
			// Gone, so the resume asks for the track again, and nothing answers.
			track.finish();
			track.close();
			const second = wireOf(fx.broadcast).requested();
			const parameters = new Parameters();
			parameters.forward = true;
			await client.writer.u53(SubscribeUpdate.id);
			await new SubscribeUpdate({ requestId: 2n, parameters }).encode(client.writer, version);
			const resumed = await second;
			if (!resumed) throw new Error("the resume asked for nothing");
			expect(resumed.demand().wanted.peek()).not.toBeUndefined();

			if (version <= Version.DRAFT_18) client.writer.close();
			else client.reader.stop(new Error("cancel"));
			await serving;
			expect(resumed.demand().wanted.peek()).toBe(false);
		} finally {
			client.close();
			fx.close();
		}
	}
});

// A resume refused upstream is refused downstream with the Retry Interval the upstream asked
// for, where DOES_NOT_EXIST would derive "never retry".
test("a relay forwards a resume refusal's retry interval", async () => {
	for (const version of IETF_VERSIONS) {
		const fx = fixture(version);
		const client = await Stream.open(fx.pair.client, { version });
		const server = await Stream.accept(fx.pair.server, version);
		if (!server) throw new Error("publisher never accepted the subscribe stream");
		const first = (async () => {
			const request = await wireOf(fx.broadcast).requested();
			if (!request) throw new Error("no track was requested");
			return request.accept({ timescale: Timescale.MILLI });
		})();
		const serving = fx.pub.runSubscribe(
			new Subscribe({
				requestId: 0n,
				trackNamespace: Path.from("test"),
				trackName: "video",
				subscriberPriority: 128,
				forward: false,
			}),
			server,
		);
		try {
			expect(await client.reader.u53()).toBe(SubscribeOk.id);
			await SubscribeOk.decode(client.reader, version);
			const track = await first;
			while (track.subscription.peek() !== undefined) await track.subscription.changed();
			track.finish();
			track.close();
			const second = wireOf(fx.broadcast).requested();
			const parameters = new Parameters();
			parameters.forward = true;
			await client.writer.u53(SubscribeUpdate.id);
			await new SubscribeUpdate({ requestId: 2n, parameters }).encode(client.writer, version);
			const resumed = await second;
			if (!resumed) throw new Error("the resume asked for nothing");
			resumed.reject(new SubscribeRefused(0x10, "upstream", 5000n, version));

			expect(await client.reader.u53()).toBe(RequestError.id);
			const refused = await RequestError.decode(client.reader, version);
			expect([refused.errorCode, refused.retryInterval]).toEqual([0x10, 5000n]);
			await serving;
		} finally {
			client.close();
			fx.close();
		}
	}
});

test("Range Filters over MAX_FILTER_RANGES zero get INVALID_FILTER", async () => {
	for (const version of [Version.DRAFT_22, Version.DRAFT_23]) {
		const pair = createMockTransportPair(ALPNS[version]);
		const { pub, origin } = publisher(pair.server, { session: new NativeSession(pair.server, version, true) });
		const request = requestStream(version);
		try {
			const name = [1, 4, ...new TextEncoder().encode("test"), 5, ...new TextEncoder().encode("video")];
			const fields = [7, ...name, 1, 0x25, 0];
			const encoded = new Reader(undefined, framed(fields, version), version);
			await pub.runSubscribe(await Subscribe.decode(encoded, version), request.stream);
			await request.stream.writer.closed;
			const wire = request.wire();
			expect(await wire.u53()).toBe(RequestError.id);
			expect((await RequestError.decode(wire, version)).errorCode).toBe(0x36);
		} finally {
			request.cancel();
		}
		origin.close();
	}
});

test("RENDEZVOUS_TIMEOUT has a zero cap with TIMEOUT for a requested wait", async () => {
	for (const version of [Version.DRAFT_18, Version.DRAFT_20, Version.DRAFT_22, Version.DRAFT_23]) {
		// A wait applies only to a missing publisher; a missing track on a live one does not exist.
		for (const [namespace, trackName, live] of [
			["missing", "video", false],
			["room", "audio", true],
		] as const) {
			for (const millis of [undefined, 0, 7]) {
				const pair = createMockTransportPair(ALPNS[version]);
				const { pub, origin } = publisher(pair.server, {
					session: new NativeSession(pair.server, version, true),
				});
				const broadcast = live ? publish(origin, Path.from(namespace)) : undefined;
				const track = broadcast?.createTrack("video", { timescale: Timescale.MILLI });
				const request = requestStream(version);
				const fields = [
					7,
					1,
					namespace.length,
					...new TextEncoder().encode(namespace),
					trackName.length,
					...new TextEncoder().encode(trackName),
					...(millis === undefined ? [0] : [1, 0x04, millis]),
				];
				const msg = await Subscribe.decode(new Reader(undefined, framed(fields, version), version), version);
				try {
					await pub.runSubscribe(msg, request.stream);
					await request.stream.writer.closed;
					const wire = request.wire();
					expect(await wire.u53()).toBe(RequestError.id);
					expect((await RequestError.decode(wire, version)).errorCode).toBe(millis && !live ? 0x02 : 0x10);
				} finally {
					track?.finish();
					track?.close();
					broadcast?.close();
					origin.close();
					request.cancel();
				}
			}
		}
	}
});

test("reserved namespace requests get DOES_NOT_EXIST while other dot namespaces are served", async () => {
	for (const version of [Version.DRAFT_22, Version.DRAFT_23]) {
		for (const path of [".", "./child", ".session", ".session/extension", ".application", ".sessionish"]) {
			const pair = createMockTransportPair(ALPNS[version]);
			const { pub, origin } = publisher(pair.server, { session: new NativeSession(pair.server, version, true) });
			// Navigation segments cannot be published. A covering application
			// route still proves these reserved requests are refused before lookup.
			const navigation = path.split("/")[0] === ".";
			const claim = navigation ? origin.claim(Path.empty()) : undefined;
			const requested = claim?.requested().next();
			const broadcast = navigation ? undefined : publish(origin, Path.from(path));
			const track = broadcast?.createTrack("video", { timescale: Timescale.MILLI });
			const request = requestStream(version);
			try {
				await pub.runTrackStatusRequest(trackStatus(path), request.stream);
				await request.stream.writer.closed;
				const wire = request.wire();
				if (path.split("/")[0] === "." || path.split("/")[0] === ".session") {
					expect(await wire.u53()).toBe(RequestError.id);
					expect((await RequestError.decode(wire, version)).errorCode).toBe(0x10);
				} else {
					expect(await wire.u53()).toBe(TrackStatusOk.id);
				}
			} finally {
				request.cancel();
				track?.finish();
				track?.close();
				broadcast?.close();
				claim?.close();
				origin.close();
				if (requested) expect((await requested).done).toBe(true);
			}
		}
	}
});

/** A request's USE_VALUE token decodes but grants nothing yet, so a SUBSCRIBE outside the grant is still refused. */
test("a request token does not widen the grant", async () => {
	for (const version of [Version.DRAFT_22, Version.DRAFT_23] as const) {
		const pair = createMockTransportPair(ALPNS[version]);
		const session = new NativeSession(pair.server, version, true);
		const nothing = new Signal<Grant | undefined>({
			publish: new Path.Prefixes(),
			subscribe: new Path.Prefixes(),
		});
		const { pub, origin } = publisher(pair.server, { session, grant: nothing });
		publish(origin, Path.from("room"));

		const ascii = (text: string) => [...new TextEncoder().encode(text)];
		const token = [0x03, 0x00, 0xaa]; // USE_VALUE, type 0
		const body = [0, 1, 4, ...ascii("room"), 5, ...ascii("video"), 1, 0x03, token.length, ...token];
		const msg = await Subscribe.decode(new Reader(undefined, framed(body, version), version), version);

		const written: Uint8Array[] = [];
		const stream = new Stream({
			readable: new ReadableStream<Uint8Array>(),
			writable: new WritableStream<Uint8Array>({
				write: (chunk) => {
					written.push(new Uint8Array(chunk));
				},
			}),
			version,
		});
		await pub.runSubscribe(msg, stream);
		await stream.writer.closed;
		origin.close();

		// SUBSCRIBE_ERROR on draft-14, REQUEST_ERROR after; the code follows the Length and any Request ID.
		const wire = written.flatMap((chunk) => Array.from(chunk));
		expect(wire[0]).toBe(0x05);
		expect(unframed(Uint8Array.from(wire.slice(1)), version)[0]).toBe(
			toRequestCode("unauthorized", "subscribe", version),
		);
	}
});

// The header is part of the group's lifetime too. If it blocks on flow control, advancing
// the live edge must reset the stream without waiting for that write to finish.
test("a blocked group header is reset when the group expires", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);

	let started!: () => void;
	const headerStarted = new Promise<void>((resolve) => {
		started = resolve;
	});
	let release!: () => void;
	const blocked = new Promise<void>((resolve) => {
		release = resolve;
	});
	let reset!: () => void;
	const streamReset = new Promise<void>((resolve) => {
		reset = resolve;
	});
	const closed = new Promise<void>(() => {});
	const writable = {
		getWriter: () => ({
			closed,
			write: async () => {
				started();
				await blocked;
			},
			close: async () => {},
			abort: async () => {
				reset();
			},
		}),
		abort: async () => {},
	} as unknown as WritableStream<Uint8Array>;
	pair.server.createUnidirectionalStream = async () => writable;

	const { pub, origin } = publisher(pair.server);
	const broadcast = publish(origin, Path.from("test"));
	const track = defined(
		broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: Duration.millis(5000) }),
	);
	const client = await Stream.open(pair.client, { version: VERSION });
	const server = await Stream.accept(pair.server, VERSION);
	if (!server) throw new Error("publisher never accepted the subscribe stream");

	try {
		void pub.runSubscribe(
			new Subscribe({
				requestId: 0n,
				trackNamespace: Path.from("test"),
				trackName: "video",
				subscriberPriority: 0,
			}),
			server,
		);

		const old = hooks.createEmpty(track, 0n);
		old.writeFrame({ payload: new TextEncoder().encode("old"), timestamp: Timestamp.fromMillis(0) });
		old.finish();
		await headerStarted;

		const edge = hooks.createEmpty(track, 1n);
		edge.writeFrame({ payload: new TextEncoder().encode("edge"), timestamp: Timestamp.fromMillis(10_000) });
		edge.finish();

		// A group beyond the edge, so group 0's reach (10s, where group 1 begins) is
		// provably past the budget. A group is bounded by where its successor starts, so
		// the successor alone never convicts it: nothing yet proves group 0 ends sooner.
		const later = hooks.createEmpty(track, 2n);
		later.writeFrame({ payload: new TextEncoder().encode("later"), timestamp: Timestamp.fromMillis(20_000) });
		later.finish();

		await streamReset;
	} finally {
		release();
		client.close();
		broadcast.close();
		origin.close();
	}
});

// A finished group's stream still holds the connection until its FIN is acknowledged. One
// whose FIN never completes is waited on only while the group is within the budget, then
// reset like a stream still serving, as the Rust `GroupServe` does. The track ending first
// does not end the wait: PUBLISH_DONE waits on the stream, so the budget still judges it.
// With every byte acknowledged, only the FIN remains, so it keeps waiting for clean EOF.
test.each([false, true])(
	"a group stream whose FIN never completes resets at expiry only with bytes unacknowledged (bytes acked=%p)",
	async (acked) => {
		const clock = manual();
		const pair = createMockTransportPair(ALPN.DRAFT_18);
		acknowledging(pair.server);

		let closing!: () => void;
		const closeStarted = new Promise<void>((resolve) => {
			closing = resolve;
		});
		let reset = false;
		let resetting!: () => void;
		const streamReset = new Promise<void>((resolve) => {
			resetting = resolve;
		});
		const stalled = new WritableStream<Uint8Array>({
			start(controller) {
				// An abort while the close is in flight reaches the sink only through its signal.
				controller.signal.addEventListener("abort", () => {
					reset = true;
					resetting();
				});
			},
			close() {
				closing();
				return new Promise<void>(() => {});
			},
		});
		const asked = Promise.withResolvers<void>();
		spyOn(pair.server, "createUnidirectionalStream").mockImplementationOnce(async () =>
			withAcks(stalled, acked, asked),
		);

		const budget = Duration.millis(5000);
		const { pub, origin } = publisher(pair.server);
		const broadcast = publish(origin, Path.from("test"));
		// No subscriber max age, so the track's caps the budget.
		const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: budget }));
		const client = await Stream.open(pair.client, { version: VERSION });
		const server = await Stream.accept(pair.server, VERSION);
		if (!server) throw new Error("publisher never accepted the subscribe stream");

		try {
			void pub.runSubscribe(
				new Subscribe({
					requestId: 0n,
					trackNamespace: Path.from("test"),
					trackName: "video",
					subscriberPriority: 0,
				}),
				server,
			);

			const write = (key: bigint) => {
				const group = hooks.createEmpty(track, key);
				group.writeFrame({
					payload: new TextEncoder().encode("frame"),
					timestamp: Timestamp.fromMillis(Number(key)),
				});
				group.finish();
			};

			write(0n);
			await closeStarted;
			// The newest group is never stale, however long its FIN takes.
			await clock.advance(budget.mul(2));
			expect(reset).toBe(false);

			// Its successor presents no further, so only the wall clock since it arrived convicts
			// group 0, after the track has ended.
			write(1n);
			track.finish();
			track.close();
			await clock.advance(budget.sub(Duration.millis(1)));
			expect(reset).toBe(false);
			await clock.advance(Duration.millis(1));
			if (acked) {
				await Promise.race([asked.promise, streamReset]);
				await yieldNow();
				expect(reset).toBe(false);
			} else {
				await streamReset;
			}
		} finally {
			client.close();
			broadcast.close();
			origin.close();
		}
	},
);

/** Report `quic`'s streams' acknowledgements, as a qmux session does. Call before anything opens on it. */
function acknowledging(quic: WebTransport) {
	Object.defineProperty(quic, "transport", { value: "websocket" });
}

/**
 * `stream`, reporting every byte acknowledged when `acked`, else none. `asked` resolves once the
 * publisher first asks, which a finished stream does only when its group goes stale.
 */
function withAcks(stream: WritableStream<Uint8Array>, acked: boolean, asked: PromiseWithResolvers<void>) {
	return Object.assign(stream, {
		getStats: async () => {
			asked.resolve();
			return { bytesAcknowledged: acked ? Number.MAX_SAFE_INTEGER : 0 };
		},
	});
}

// Under a budget past the cache window, the cache evicts a stalled group and its successor
// before the budget convicts the group. The verdict still waits only for the successor's
// arrival plus the budget, not for whichever newer group the cache holds, and PUBLISH_DONE
// follows the reset.
test("a group stream whose FIN never completes is reset after the cache evicts it", async () => {
	const clock = manual();
	const pair = createMockTransportPair(ALPN.DRAFT_18);

	let closing!: () => void;
	const closeStarted = new Promise<void>((resolve) => {
		closing = resolve;
	});
	let reset = false;
	let resetting!: () => void;
	const streamReset = new Promise<void>((resolve) => {
		resetting = resolve;
	});
	const stalled = new WritableStream<Uint8Array>({
		start(controller) {
			controller.signal.addEventListener("abort", () => {
				reset = true;
				resetting();
			});
		},
		close() {
			closing();
			return new Promise<void>(() => {});
		},
	});
	spyOn(pair.server, "createUnidirectionalStream").mockImplementationOnce(async () => stalled);

	// Twice the cache's idle window.
	const budget = Duration.millis(60_000);
	const { pub, origin } = publisher(pair.server);
	const broadcast = publish(origin, Path.from("test"));
	const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: budget }));
	const client = await Stream.open(pair.client, { version: VERSION });
	const server = await Stream.accept(pair.server, VERSION);
	if (!server) throw new Error("publisher never accepted the subscribe stream");

	try {
		const running = pub.runSubscribe(
			new Subscribe({
				requestId: 0n,
				trackNamespace: Path.from("test"),
				trackName: "video",
				subscriberPriority: 0,
			}),
			server,
		);
		expect(await client.reader.u53()).toBe(SubscribeOk.id);
		await SubscribeOk.decode(client.reader, VERSION);

		// Timestamps a millisecond apart, so only the wall clock since group 1 arrived convicts group 0.
		const write = (key: bigint) => {
			const group = hooks.createEmpty(track, key);
			group.writeFrame({
				payload: new TextEncoder().encode("frame"),
				timestamp: Timestamp.fromMillis(Number(key)),
			});
			group.finish();
		};

		write(0n);
		await closeStarted;
		write(1n);
		// A later group, so a verdict that forgot group 1 would wait for this one's deadline.
		const later = Duration.millis(10_000);
		await clock.advance(later);
		write(2n);
		track.finish();
		track.close();

		await clock.advance(budget.sub(later).sub(Duration.millis(1)));
		expect(reset).toBe(false);
		await clock.advance(Duration.millis(1));
		await streamReset;

		await running;
		expect(await client.reader.u53()).toBe(PublishDone.id);
		await PublishDone.decode(client.reader, VERSION);
	} finally {
		client.close();
		broadcast.close();
		origin.close();
	}
});

// A group can go stale while its stream is still opening. Serving it must abandon the group
// without starting a write: an abandoned write rejects once the stream resets, and nothing
// would handle it (Node exits on the first unhandled rejection).
test("a group that goes stale while its stream opens writes nothing", async () => {
	const unhandled: unknown[] = [];
	const onUnhandled = (reason: unknown) => unhandled.push(reason);

	const pair = createMockTransportPair(ALPN.DRAFT_18);
	let requested!: () => void;
	const opening = new Promise<void>((resolve) => {
		requested = resolve;
	});
	let open!: () => void;
	const opened = new Promise<void>((resolve) => {
		open = resolve;
	});
	let reset!: (reason: unknown) => void;
	const streamReset = new Promise<unknown>((resolve) => {
		reset = resolve;
	});
	let writes = 0;
	const stale = new WritableStream<Uint8Array>({
		write() {
			writes++;
			throw new Error("write into an abandoned stream");
		},
		abort: (reason) => reset(reason),
	});
	spyOn(pair.server, "createUnidirectionalStream").mockImplementationOnce(async () => {
		requested();
		await opened;
		return stale;
	});

	const { pub, origin } = publisher(pair.server);
	const broadcast = publish(origin, Path.from("test"));
	const track = defined(
		broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: Duration.millis(5000) }),
	);
	const client = await Stream.open(pair.client, { version: VERSION });
	const server = await Stream.accept(pair.server, VERSION);
	if (!server) throw new Error("publisher never accepted the subscribe stream");

	try {
		process.on("unhandledRejection", onUnhandled);
		void pub.runSubscribe(
			new Subscribe({
				requestId: 0n,
				trackNamespace: Path.from("test"),
				trackName: "video",
				subscriberPriority: 0,
			}),
			server,
		);

		const write = (key: bigint, ms: number) => {
			const group = hooks.createEmpty(track, key);
			group.writeFrame({ payload: new TextEncoder().encode("frame"), timestamp: Timestamp.fromMillis(ms) });
			group.finish();
		};
		write(0n, 0);
		await opening;

		// A group beyond the edge, so group 0's reach (where group 1 begins) is provably past
		// the budget: a successor alone never convicts it.
		write(1n, 10_000);
		write(2n, 20_000);
		open();

		// The slot goes to the next group in line, itself past the budget by now, so it is
		// reset without carrying anything.
		await streamReset;
		expect(writes).toBe(0);
		await yieldNow();
		expect(unhandled).toEqual([]);
	} finally {
		process.off("unhandledRejection", onUnhandled);
		client.close();
		broadcast.close();
		origin.close();
	}
});

/**
 * Every advertisement waits a round trip for the peer's reply. A broadcast published in
 * that window has to survive it: the loop is not watching the signal while it waits, so
 * a listener registered afterwards would sleep through the notification and leave the
 * namespace unadvertised until something unrelated changed.
 */
test("a broadcast published mid-advertisement is still announced", async () => {
	using clock = manual();
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const { pub, origin } = publisher(pair.server);

	publish(origin, Path.from("first"));

	void pub.runPublishNamespaces();

	// Take the first advertisement but withhold the reply, parking the loop.
	const one = await nextStream(pair.client);
	expect(await readPublishNamespace(one)).toBe(Path.from("first"));

	// Reconciliation after the reply must leave the first, already offered row alone.
	const reads = countReads(defined(wireOf(origin.consume()).advertised.peek()?.get(Path.from("first"))?.[0]));

	// Publish while the loop is parked on that reply.
	publish(origin, Path.from("second"));
	await clock.advance(Duration.ZERO);

	await acceptPublishNamespace(one);

	const two = await nextStream(pair.client);
	expect(await readPublishNamespace(two)).toBe(Path.from("second"));
	await acceptPublishNamespace(two);
	expect(reads()).toBe(0);

	origin.close();
});

/**
 * An advertisement out of stream credit gives up its wait, since the loop has to get back to
 * the withdrawal that frees some.
 */
test("a broadcast that closes frees its stream for one waiting on stream credit", async () => {
	using clock = manual();
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const create = pair.server.createBidirectionalStream.bind(pair.server);
	let credit = 1;
	// Without credit, Chrome refuses a create.
	pair.server.createBidirectionalStream = async (options) => {
		if (credit === 0) throw new DOMException("Failed to create bidirectional stream.", "NetworkError");
		credit--;
		return create(options);
	};
	const { pub, origin } = publisher(pair.server);
	const first = publish(origin, Path.from("first"));
	void pub.runPublishNamespaces();
	const one = await nextStream(pair.client);
	await readPublishNamespace(one);
	await acceptPublishNamespace(one);

	publish(origin, Path.from("second"));
	await clock.advance(Duration.ZERO);
	first.close();
	const withdrawn = one.reader.done().catch(error);
	await clock.advance(Duration.secs(10));
	expect(await withdrawn).toMatchObject({ code: StreamCode.Cancel });

	credit = 1;
	const two = await clock.drive(nextStream(pair.client));
	expect(await readPublishNamespace(two)).toBe(Path.from("second"));
	origin.close();
});

/**
 * A peer may decline an advertisement and stay connected. Recording it as advertised
 * anyway would strand the namespace: nothing re-adds it to the diff, so it would never
 * be offered again for the life of the session.
 */
test("a declined advertisement is retried on the next change", async () => {
	using clock = manual();
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const { pub, origin } = publisher(pair.server);

	publish(origin, Path.from("first"));

	void pub.runPublishNamespaces();

	const declined = await nextStream(pair.client);
	expect(await readPublishNamespace(declined)).toBe(Path.from("first"));
	await declinePublishNamespace(declined);

	// Any later change re-runs the diff, which is where the refused namespace has to
	// reappear rather than being remembered as up.
	publish(origin, Path.from("second"));

	const seen = new Set<Path.Valid>();
	for (let i = 0; i < 2; i++) {
		// The refusal asked for a 1ms wait before the namespace is offered again.
		const stream = await clock.drive(nextStream(pair.client));
		seen.add(await readPublishNamespace(stream));
		await acceptPublishNamespace(stream);
	}

	expect(seen).toContain(Path.from("second"));
	expect(seen).toContain(Path.from("first"));

	origin.close();
});

/**
 * A SUBSCRIBE_NAMESPACE below an advertised route still hears that route: it serves the
 * requested prefix, so it lands as the empty suffix, then paths beneath the prefix follow
 * as their own suffixes. Matches the Lite publisher and Rust.
 */
test("a subscription below an advertised route hears it as the empty suffix", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const { pub, origin } = publisher(pair.server, { requiresSolicitation: true });
	publish(origin, Path.from("dash"));

	const subscription = await Stream.open(pair.client, { version: VERSION });
	const accepted = await Stream.accept(pair.server, VERSION);
	if (!accepted) throw new Error("the subscription stream was never accepted");
	void pub.runSubscribeNamespace(
		new SubscribeNamespace({ requestId: 0n, namespace: Path.from("dash/nobody") }),
		accepted,
	);

	const entry = async () => {
		expect(await subscription.reader.u53()).toBe(SubscribeNamespaceEntry.id);
		return (await SubscribeNamespaceEntry.decode(subscription.reader, VERSION)).suffix;
	};

	expect(await subscription.reader.u53()).toBe(RequestOk.id);
	await RequestOk.decode(subscription.reader, VERSION);
	expect(await entry()).toBe(Path.empty());

	publish(origin, Path.from("dash/nobody/cam"));
	expect(await entry()).toBe(Path.from("cam"));

	subscription.close();
	origin.close();
});

/**
 * A scoped route covers only what it claims: `room` claiming `room/chat` cannot serve
 * `room/video`, so a subscription there must not hear it as the empty suffix.
 */
test("a subscription outside a covering route's claim does not hear it", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const { pub, origin } = publisher(pair.server, { requiresSolicitation: true });
	const chat = origin.scope(Path.empty(), new Path.Prefixes([Path.Prefix.parse(Path.from("room/chat"))]));
	const dynamic = chat.claim(Path.from("room"));

	const subscription = await Stream.open(pair.client, { version: VERSION });
	const accepted = await Stream.accept(pair.server, VERSION);
	if (!accepted) throw new Error("the subscription stream was never accepted");
	void pub.runSubscribeNamespace(
		new SubscribeNamespace({ requestId: 0n, namespace: Path.from("room/video") }),
		accepted,
	);

	expect(await subscription.reader.u53()).toBe(RequestOk.id);
	await RequestOk.decode(subscription.reader, VERSION);

	// The first entry is the broadcast beneath the prefix, not the out-of-claim cover.
	publish(origin, Path.from("room/video/cam"));
	expect(await subscription.reader.u53()).toBe(SubscribeNamespaceEntry.id);
	expect((await SubscribeNamespaceEntry.decode(subscription.reader, VERSION)).suffix).toBe(Path.from("cam"));

	dynamic.close();
	subscription.close();
	origin.close();
});

/**
 * A handle limited to exact `room` never reaches `room/private`, so a subscription there must not
 * hear the claim at `room`; one between nested exact paths does, since the claim serves the deeper.
 */
test("a subscription beneath an exact path does not hear the claim covering it", async () => {
	const cases: [string[], string, number][] = [
		[["room"], "room/private", 0],
		[["room"], "room", 1],
		[["room", "room/a/b"], "room/a", 1],
		[["room", "room/a/b"], "room/a/b/c", 0],
	];
	for (const [paths, asked, count] of cases) {
		const pair = createMockTransportPair(ALPN.DRAFT_18);
		const { pub, origin } = publisher(pair.server, {
			requiresSolicitation: true,
			consume: (origin) =>
				origin
					.scopeExact(
						Path.empty(),
						paths.map((path) => Path.from(path)),
					)
					.consume(),
		});
		const room = origin.claim(Path.from("room"));
		const subscription = await Stream.open(pair.client, { version: VERSION });
		const accepted = await Stream.accept(pair.server, VERSION);
		if (!accepted) throw new Error("the subscription stream was never accepted");
		void pub.runSubscribeNamespace(
			new SubscribeNamespace({ requestId: 0n, namespace: Path.from(asked) }),
			accepted,
		);
		expect(await subscription.reader.u53()).toBe(RequestOk.id);
		await RequestOk.decode(subscription.reader, VERSION);
		await yieldNow();
		// Closing the origin ends the request, after an end for each entry it sent.
		origin.close();
		let heard = 0;
		while (!(await subscription.reader.done())) {
			if ((await subscription.reader.u53()) !== SubscribeNamespaceEntry.id) break;
			await SubscribeNamespaceEntry.decode(subscription.reader, VERSION);
			heard++;
		}
		expect([paths, asked, heard]).toEqual([paths, asked, count]);
		room.close();
		subscription.close();
	}
});

/**
 * A claim from an exact scope covering the subscribed namespace from above is heard only when it
 * serves a path there the publishing scope may ask for.
 */
test("a subscription hears a covering exact claim only where it serves the publishing scope", async () => {
	const cases: [string[], number][] = [
		[["room", "room/a/b"], 0],
		[["room", "room/a"], 1],
	];
	for (const [publishing, count] of cases) {
		const pair = createMockTransportPair(ALPN.DRAFT_18);
		const { pub, origin } = publisher(pair.server, {
			requiresSolicitation: true,
			consume: (origin) =>
				origin
					.scopeExact(
						Path.empty(),
						publishing.map((path) => Path.from(path)),
					)
					.consume(),
		});
		const room = origin.scopeExact(Path.empty(), [Path.from("room"), Path.from("room/a")]).claim(Path.from("room"));
		const subscription = await Stream.open(pair.client, { version: VERSION });
		const accepted = await Stream.accept(pair.server, VERSION);
		if (!accepted) throw new Error("the subscription stream was never accepted");
		void pub.runSubscribeNamespace(
			new SubscribeNamespace({ requestId: 0n, namespace: Path.from("room/a") }),
			accepted,
		);
		expect(await subscription.reader.u53()).toBe(RequestOk.id);
		await RequestOk.decode(subscription.reader, VERSION);
		await yieldNow();
		// Closing the origin ends the request, after an end for each entry it sent.
		origin.close();
		let heard = 0;
		while (!(await subscription.reader.done())) {
			if ((await subscription.reader.u53()) !== SubscribeNamespaceEntry.id) break;
			await SubscribeNamespaceEntry.decode(subscription.reader, VERSION);
			heard++;
		}
		expect([publishing, heard]).toEqual([publishing, count]);
		room.close();
		subscription.close();
	}
});

/**
 * A cheaper route claiming `room/chat` does not hide a costlier `room/video` route at the
 * same prefix from a subscription at `room/video`.
 */
test("a subscription hears the best covering route its claim allows", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const { pub, origin } = publisher(pair.server, { requiresSolicitation: true });
	const scoped = (path: string) =>
		origin.scope(Path.empty(), new Path.Prefixes([Path.Prefix.parse(Path.from(path))]));
	const chat = scoped("room/chat").claim(Path.from("room"), { cost: 1n });
	const video = scoped("room/video").claim(Path.from("room"), { cost: 5n });

	const subscription = await Stream.open(pair.client, { version: VERSION });
	const accepted = await Stream.accept(pair.server, VERSION);
	if (!accepted) throw new Error("the subscription stream was never accepted");
	void pub.runSubscribeNamespace(
		new SubscribeNamespace({ requestId: 0n, namespace: Path.from("room/video") }),
		accepted,
	);

	expect(await subscription.reader.u53()).toBe(RequestOk.id);
	await RequestOk.decode(subscription.reader, VERSION);

	// The first entry is the video route as the empty suffix, not a later broadcast beneath it.
	publish(origin, Path.from("room/video/cam"));
	expect(await subscription.reader.u53()).toBe(SubscribeNamespaceEntry.id);
	expect((await SubscribeNamespaceEntry.decode(subscription.reader, VERSION)).suffix).toBe(Path.empty());

	video.close();
	chat.close();
	subscription.close();
	origin.close();
});

/**
 * A served root collapses every covering route to the empty suffix. A narrow one claiming
 * only `tenant/chat` must not hide a broader one from a subscription at `video`.
 */
test("a subscription hears a broader covering route when the narrowest cannot serve it", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const origin = new OriginProducer();
	const tenant = origin.scope(Path.from("tenant"), Path.Prefixes.all());
	const pub = new Publisher({
		quic: pair.server,
		session: new NativeSession(pair.server, VERSION, true),
		publish: tenant.consume(),
		requiresSolicitation: true,
	});
	const chat = origin
		.scope(Path.empty(), new Path.Prefixes([Path.Prefix.parse(Path.from("tenant/chat"))]))
		.claim(Path.from("tenant"));
	const broad = origin.claim(Path.empty(), { cost: 5n });

	const subscription = await Stream.open(pair.client, { version: VERSION });
	const accepted = await Stream.accept(pair.server, VERSION);
	if (!accepted) throw new Error("the subscription stream was never accepted");
	void pub.runSubscribeNamespace(new SubscribeNamespace({ requestId: 0n, namespace: Path.from("video") }), accepted);

	expect(await subscription.reader.u53()).toBe(RequestOk.id);
	await RequestOk.decode(subscription.reader, VERSION);

	// The first entry is the broad route as the empty suffix, not a later broadcast beneath it.
	publish(origin, Path.from("tenant/video/cam"));
	expect(await subscription.reader.u53()).toBe(SubscribeNamespaceEntry.id);
	expect((await SubscribeNamespaceEntry.decode(subscription.reader, VERSION)).suffix).toBe(Path.empty());

	broad.close();
	chat.close();
	subscription.close();
	origin.close();
});

/**
 * The claim is presented relative to the served origin's root, like the route's key: a
 * publisher serving `tenant` offers `room` (claiming `tenant/room/chat`) to a
 * subscription at `room/chat`.
 */
test("a covering route's claim is compared relative to the served root", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const origin = new OriginProducer();
	const tenant = origin.scope(Path.from("tenant"), Path.Prefixes.all());
	const pub = new Publisher({
		quic: pair.server,
		session: new NativeSession(pair.server, VERSION, true),
		publish: tenant.consume(),
		requiresSolicitation: true,
	});
	const chat = origin.scope(Path.empty(), new Path.Prefixes([Path.Prefix.parse(Path.from("tenant/room/chat"))]));
	const dynamic = chat.claim(Path.from("tenant/room"));

	const subscription = await Stream.open(pair.client, { version: VERSION });
	const accepted = await Stream.accept(pair.server, VERSION);
	if (!accepted) throw new Error("the subscription stream was never accepted");
	void pub.runSubscribeNamespace(
		new SubscribeNamespace({ requestId: 0n, namespace: Path.from("room/chat") }),
		accepted,
	);

	expect(await subscription.reader.u53()).toBe(RequestOk.id);
	await RequestOk.decode(subscription.reader, VERSION);
	expect(await subscription.reader.u53()).toBe(SubscribeNamespaceEntry.id);
	expect((await SubscribeNamespaceEntry.decode(subscription.reader, VERSION)).suffix).toBe(Path.empty());

	dynamic.close();
	subscription.close();
	origin.close();
});

/**
 * Claimed at `room` itself through a scope of exactly `room` and `room/a/b`, the claim is filed
 * at both: a subscription at either hears it, and one at a path neither covers does not.
 */
test("a subscription hears a claim from an exact scope at each exact path it serves", async () => {
	for (const [root, asked, told] of [
		["", "room/a/b", true],
		["room/a", "b", true],
		["", "room", true],
		["", "room/a/x", false],
		["room/a", "x", false],
	] as const) {
		const pair = createMockTransportPair(ALPN.DRAFT_18);
		const origin = new OriginProducer();
		const claim = origin
			.scopeExact(Path.empty(), [Path.from("room"), Path.from("room/a/b")])
			.claim(Path.from("room"));
		const pub = new Publisher({
			quic: pair.server,
			session: new NativeSession(pair.server, VERSION, true),
			publish: origin.scope(Path.from(root), Path.Prefixes.all()).consume(),
			requiresSolicitation: true,
		});
		const subscription = await Stream.open(pair.client, { version: VERSION });
		const accepted = await Stream.accept(pair.server, VERSION);
		if (!accepted) throw new Error("the subscription stream was never accepted");
		void pub.runSubscribeNamespace(
			new SubscribeNamespace({ requestId: 0n, namespace: Path.from(asked) }),
			accepted,
		);
		expect(await subscription.reader.u53()).toBe(RequestOk.id);
		await RequestOk.decode(subscription.reader, VERSION);

		// A broadcast beneath the prefix follows, so a subscription told nothing hears it first.
		publish(origin, Path.join(Path.join(Path.from(root), Path.from(asked)), Path.from("cam")));
		expect(await subscription.reader.u53()).toBe(SubscribeNamespaceEntry.id);
		const { suffix } = await SubscribeNamespaceEntry.decode(subscription.reader, VERSION);
		expect([root, asked, suffix]).toEqual([root, asked, told ? Path.empty() : Path.from("cam")]);
		claim.close();
		subscription.close();
		origin.close();
	}
});

/**
 * Unsolicited, a served root is advertised by the claim a request for it takes: not by one from
 * an exact scope that serves only a path beneath the root.
 */
test("a served root is not advertised by a claim that serves only a path beneath it", async () => {
	for (const [root, own] of [
		["room/a/b", true],
		["room/a", false],
	] as const) {
		const pair = createMockTransportPair(ALPN.DRAFT_18);
		const origin = new OriginProducer();
		const broad = origin.claim(Path.empty());
		const claim = origin
			.scopeExact(Path.empty(), [Path.from("room"), Path.from("room/a/b")])
			.claim(Path.from("room"));
		const served = origin.scope(Path.from(root), Path.Prefixes.all()).consume();
		const pub = new Publisher({
			quic: pair.server,
			session: new NativeSession(pair.server, VERSION, true),
			publish: served,
			requiresSolicitation: false,
		});
		void pub.runPublishNamespaces();
		// The root's stream, whichever order the rows beneath it are announced in.
		let first = await nextStream(pair.client);
		while ((await readPublishNamespace(first)) !== Path.empty()) {
			await acceptPublishNamespace(first);
			first = await nextStream(pair.client);
		}
		await acceptPublishNamespace(first);
		// Withdrawn, the claim that was advertised ends its stream; the other leaves it open.
		const ended = first.reader.closed.then(() => true);
		(own ? broad : claim).close();
		for (let i = 0; i < 20; i++) await yieldNow();
		expect([root, await Promise.race([ended, yieldNow().then(() => false)])]).toEqual([root, false]);
		origin.close();
		pair.client.close();
		pair.server.close();
	}
});

/**
 * A peer that refuses an advertisement with a retry interval of 0 is asking not to be
 * offered it again, and a relay says the same when another session only still holds the
 * name. So the offer comes back, but slowly: after 5 s and not before, on a wait that
 * doubles, and once a minute at most from then on. That keeps a permanent refusal
 * (unauthorized, uninterested) from becoming a request every few seconds for the life of
 * the session.
 */
test("a refusal that forbids retrying comes back on a slow backoff", async () => {
	const times = await offerTimes(Array(8).fill("refuse"));
	expectWaits(times, [5, 10, 20, 40, 60, 60, 60]);
});

/**
 * An acceptance starts the wait over: a peer that took the namespace and refuses it again
 * later is asked again after 5 s, not after the wait it had built up before.
 */
test("an acceptance resets the refusal wait", async () => {
	// Refused twice, so the next refusal would wait 20 s. Taken, then ended by the peer,
	// which brings the offer back at once.
	const times = await offerTimes(["refuse", "refuse", "accept", "refuse", "refuse"]);
	expect(times[3] - times[2]).toBeLessThan(6_000);
	expectWaits(times.slice(3), [5]);
});

/** How late an offer may come past its wait: the retry wakes for the wait itself, so only a step. */
const SWEEP_SLACK = 200;

/** Expect each offer at `times` to come back after the next of `waits` seconds, never sooner. */
function expectWaits(times: number[], waits: number[]) {
	expect(times.length).toBeGreaterThan(waits.length);
	waits.forEach((wait, i) => {
		const gap = times[i + 1] - times[i];
		if (gap < wait * 1000 || gap >= wait * 1000 + SWEEP_SLACK) {
			throw new Error(`expected a ${wait} s wait: offers at ${times.join(", ")} ms`);
		}
	});
}

/**
 * Offer one namespace to a peer that answers each offer with the next of `answers`: a
 * refusal with a retry interval of 0, or an acceptance it then ends. The clock steps 100 ms
 * at a time; returns when each offer came, in milliseconds from the first.
 */
async function offerTimes(answers: ("refuse" | "accept")[]): Promise<number[]> {
	const { clock, pub, origin, streams, close } = clustered();
	try {
		wireOf(origin.route(Path.from("lonely"), { hidden: true })).update({ hops: [VIA], cost: 4n });
		void pub.runPublishNamespaces();
		await clock.advance(Duration.ZERO);

		const times: number[] = [];
		let elapsed = 0;
		for (const answer of answers) {
			while (streams.length === 0) {
				if (elapsed > 600_000) throw new Error(`no offer after ${times.join(", ")} ms`);
				await clock.advance(Duration.millis(100));
				elapsed += 100;
			}
			times.push(elapsed);
			const stream = await take(clock, streams);
			if (answer === "accept") {
				await acceptClustered(stream);
				stream.writer.close();
			} else {
				expect(await stream.reader.u53()).toBe(PublishNamespace.id);
				await PublishNamespace.decode(stream.reader, VERSION, CLUSTER);
				await declinePublishNamespace(stream, 0n);
			}
			await clock.advance(Duration.ZERO);
		}
		return times;
	} finally {
		close();
	}
}

/**
 * The same rule with no gap to observe: republishing a path swaps the routing front in one
 * mutation, so the path never leaves the origin's map and only the front says the peer is
 * being offered a different broadcast. Keying the refusal on the path alone would strand
 * the replacement for the life of the session.
 */
test("republishing a path clears a refusal without unannouncing first", async () => {
	using clock = manual();
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const { pub, origin } = publisher(pair.server);

	publish(origin, Path.from("recycled"));

	void pub.runPublishNamespaces();

	const declined = await nextStream(pair.client);
	expect(await readPublishNamespace(declined)).toBe(Path.from("recycled"));
	await declinePublishNamespace(declined, 0n);
	await clock.advance(Duration.ZERO);

	// A new broadcast takes the path over outright: no close, no gap.
	publish(origin, Path.from("recycled"));

	const retried = await nextStream(pair.client);
	expect(await readPublishNamespace(retried)).toBe(Path.from("recycled"));
	await acceptPublishNamespace(retried);

	origin.close();
});

/**
 * A new identity on the same broadcast handle is another publisher identity, so a refusal of
 * the old one does not strand it. Rust gets this from the END and START an identity change
 * delivers.
 */
test("a new identity at the same path clears a refusal", async () => {
	using clock = manual();
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const { pub, origin } = publisher(pair.server);

	const broadcast = origin.route(Path.from("restarted"), { identity: { id: Identity.random(), epoch: 0n } });

	void pub.runPublishNamespaces();

	const declined = await nextStream(pair.client);
	expect(await readPublishNamespace(declined)).toBe(Path.from("restarted"));
	await declinePublishNamespace(declined, 0n);
	await clock.advance(Duration.ZERO);

	wireOf(broadcast).update({ ...wireOf(broadcast).info, identity: Identity.random() });

	const retried = await nextStream(pair.client);
	expect(await readPublishNamespace(retried)).toBe(Path.from("restarted"));
	await acceptPublishNamespace(retried);

	origin.close();
});

/**
 * A refusal belongs to the namespace, not the path forever. Unannouncing takes it with
 * it, so a fresh broadcast at the same path is offered again; keeping it would strand
 * that path for the life of the session with no timer able to recover it. Rust gets this
 * by rebuilding the watched entry on re-announce.
 */
test("re-announcing a path clears a refusal that forbade retrying", async () => {
	using clock = manual();
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const { pub, origin } = publisher(pair.server);

	const first = publish(origin, Path.from("recycled"));

	void pub.runPublishNamespaces();

	const declined = await nextStream(pair.client);
	expect(await readPublishNamespace(declined)).toBe(Path.from("recycled"));
	await declinePublishNamespace(declined, 0n);

	// The broadcast goes away, taking the refusal with it, and a new one takes its place.
	first.close();
	await clock.advance(Duration.ZERO);
	publish(origin, Path.from("recycled"));

	const retried = await nextStream(pair.client);
	expect(await readPublishNamespace(retried)).toBe(Path.from("recycled"));
	await acceptPublishNamespace(retried);

	origin.close();
});

/**
 * The origin outlives the session and its signal never ends, so a closed connection
 * reaches this loop through nothing it watches. Left unbounded it parks on the shared
 * origin forever, waking on an unrelated publish to fail against a dead transport.
 */
test("closing the session ends the unsolicited announce loop", async () => {
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const { pub, origin } = publisher(pair.server);

	publish(origin, Path.from("first"));

	const loop = pub.runPublishNamespaces();

	const one = await nextStream(pair.client);
	expect(await readPublishNamespace(one)).toBe(Path.from("first"));
	await acceptPublishNamespace(one);

	// The session ends. The origin is untouched: it is shared, and other sessions keep using it.
	pair.server.close();

	// Ending with the session's error is ending too: the close fails its open streams.
	await loop.catch(() => undefined);

	// The origin really did survive the session, so publishing into it is still valid.
	publish(origin, Path.from("second"));
	origin.close();
});

/**
 * A peer that declared a Hop ID gets one on every advertisement: it is what lets the peer
 * tell that an advertisement it hears back came from us. A peer that declared nothing has
 * not read ours either, so sending it the parameters would be a protocol violation.
 */
test("an advertisement carries our hop id once the peer declared one", async () => {
	const self: Hop = toHop(7n);

	for (const peer of [toHop(9n), undefined]) {
		const pair = createMockTransportPair(ALPN.DRAFT_18);
		const { pub, origin } = publisher(pair.server, { cluster: { self, peer } });
		publish(origin, Path.from("mine"));
		void pub.runPublishNamespaces();

		const stream = await nextStream(pair.client);
		expect(await stream.reader.u53()).toBe(PublishNamespace.id);

		if (peer === undefined) {
			// Nothing negotiated, so the parameters are absent: reading the message as a
			// negotiated one finds no HOP_PATH and rejects.
			await expect(PublishNamespace.decode(stream.reader, VERSION, CLUSTER)).rejects.toThrow();
		} else {
			// Our own Hop ID is the last entry, and we originate everything we advertise,
			// so it is the only one. The cost is 0: we are already producing the content.
			const msg = await PublishNamespace.decode(stream.reader, VERSION, CLUSTER);
			expect(msg.trackNamespace).toBe(Path.from("mine"));
			expect(msg.params.cluster).toEqual({ hops: [self], cost: 0n });
			await acceptPublishNamespace(stream);
		}

		origin.close();
	}
});

/** Advance time in steps until `done` holds, failing once `limit` has passed without it. */
async function advanceUntil(clock: Manual, done: () => boolean, limit: number, step = 50) {
	for (let elapsed = 0; !done(); elapsed += step) {
		if (elapsed >= limit) throw new Error(`still waiting after ${limit}ms`);
		await clock.advance(Duration.millis(step));
	}
}

/** How a promise has settled so far, read without awaiting it. */
function watch<T>(promise: Promise<T>): { state: "pending" | "resolved" | "rejected"; value?: T } {
	const status: { state: "pending" | "resolved" | "rejected"; value?: T } = { state: "pending" };
	promise.then(
		(value) => {
			status.state = "resolved";
			status.value = value;
		},
		() => {
			status.state = "rejected";
		},
	);
	return status;
}

/**
 * Every stream the publisher opens, in order, collected as they arrive so a test can ask
 * whether one came without a timer.
 */
function accepted(transport: WebTransport): Stream[] {
	const queue: Stream[] = [];
	void (async () => {
		const reader = transport.incomingBidirectionalStreams.getReader();
		for (;;) {
			const next = await reader.read().catch(() => undefined);
			if (!next || next.done) return;
			queue.push(new Stream({ readable: next.value.readable, writable: next.value.writable, version: VERSION }));
		}
	})();
	return queue;
}

/** Take the next stream the publisher opened, failing if it has not opened one. */
async function take(clock: Manual, queue: Stream[]): Promise<Stream> {
	await clock.advance(Duration.ZERO);
	const stream = queue.shift();
	if (!stream) throw new Error("expected the publisher to open a stream");
	return stream;
}

/** Read one PUBLISH_NAMESPACE and its cluster parameters, then accept it. */
async function acceptClustered(stream: Stream): Promise<Cluster.Advert | undefined> {
	expect(await stream.reader.u53()).toBe(PublishNamespace.id);
	const msg = await PublishNamespace.decode(stream.reader, VERSION, CLUSTER);
	await acceptPublishNamespace(stream);
	return msg.params.cluster;
}

/** Read one REQUEST_UPDATE off a PUBLISH_NAMESPACE stream. */
async function readUpdate(stream: Stream): Promise<Cluster.Update> {
	expect(await stream.reader.u53()).toBe(PublishNamespaceUpdate.id);
	return (await PublishNamespaceUpdate.decode(stream.reader, VERSION)).update;
}

/** A clustered publisher on a manual clock, with every stream it opens collected. */
function clustered(requiresSolicitation = false, auth?: Tokens) {
	const clock = manual();
	const self: Hop = toHop(7n);
	const peer: Hop = toHop(9n);
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const { pub, origin } = publisher(pair.server, { cluster: { self, peer }, requiresSolicitation, auth });
	const streams = accepted(pair.client);
	const close = () => {
		origin.close();
	};
	return { clock, self, pair, pub, origin, streams, close };
}

const VIA: Hop = toHop(3n);
const MID: Hop = toHop(4n);
const OTHER: Hop = toHop(5n);

// A PUBLISH_NAMESPACE carries only changed fields in REQUEST_UPDATE. After each
// acknowledgement the same request stays live, including when the original publisher changes.
test("a price or hop change sends one REQUEST_UPDATE on the held namespace", async () => {
	const { clock, self, pub, origin, streams, close } = clustered();
	try {
		const broadcast = origin.route(Path.from("mine"), { hidden: true });
		wireOf(broadcast).update({ hops: [VIA], cost: 4n });
		void pub.runPublishNamespaces();

		const stream = await take(clock, streams);
		expect(await acceptClustered(stream)).toEqual({ hops: [VIA, self], cost: 4n });

		const changes = [
			{ hops: [VIA], cost: 8n, expected: { hops: undefined, cost: 8n } },
			// Omitting zero would leave the peer holding the old price.
			{ hops: [VIA], cost: 0n, expected: { hops: undefined, cost: 0n } },
			{ hops: [OTHER], cost: 0n, expected: { hops: [OTHER, self], cost: undefined } },
			{ hops: [OTHER, MID], cost: 0n, expected: { hops: [OTHER, MID, self], cost: undefined } },
		];
		for (const { hops, cost, expected } of changes) {
			wireOf(broadcast).update({ hops, cost });
			const update = watch(readUpdate(stream));
			await clock.advance(Duration.ZERO);
			expect(update).toEqual({ state: "resolved", value: expected });
			await acceptPublishNamespace(stream);
			await clock.advance(Duration.ZERO);
			expect(streams).toHaveLength(0);
		}

		const more = watch(stream.reader.done());
		await clock.advance(Duration.ZERO);
		expect(more.state).toBe("pending");
		expect(streams).toHaveLength(0);
	} finally {
		close();
	}
});

/**
 * NAMESPACE has no REQUEST_UPDATE; the receiver reads a repeat as a replacement. That holds
 * for a new original publisher too.
 */
test.each([
	["a hop path and cost change", [VIA, MID], 8n],
	["a first-hop change", [OTHER], 4n],
] as const)("a solicited namespace takes %s as one NAMESPACE and no NAMESPACE_DONE", async (_, hops, cost) => {
	const { clock, self, pair, pub, origin, close } = clustered(true);
	try {
		const broadcast = origin.route(Path.from("mine"), { hidden: true });
		wireOf(broadcast).update({ hops: [VIA], cost: 4n });

		const subscription = await Stream.open(pair.client, { version: VERSION });
		const stream = await Stream.accept(pair.server, VERSION);
		if (!stream) throw new Error("the subscription stream was never accepted");
		void pub.runSubscribeNamespace(new SubscribeNamespace({ requestId: 0n, namespace: Path.empty() }), stream);

		const entry = async () => {
			expect(await subscription.reader.u53()).toBe(SubscribeNamespaceEntry.id);
			return await SubscribeNamespaceEntry.decode(subscription.reader, VERSION, CLUSTER);
		};

		expect(await subscription.reader.u53()).toBe(RequestOk.id);
		await RequestOk.decode(subscription.reader, VERSION);
		expect(await entry()).toMatchObject({
			suffix: Path.from("mine"),
			params: { cluster: { hops: [VIA, self], cost: 4n } },
		});

		wireOf(broadcast).update({ hops: [...hops], cost });
		expect(await entry()).toMatchObject({
			suffix: Path.from("mine"),
			params: { cluster: { hops: [...hops, self], cost } },
		});

		const more = watch(subscription.reader.u53());
		await clock.advance(Duration.ZERO);
		expect(more.state).toBe("pending");
		subscription.close();
	} finally {
		close();
	}
});

/** A different broadcast is not an update: it withdraws the old one and advertises again. */
function republish(origin: OriginProducer, old: BroadcastProducer) {
	const next = origin.route(Path.from("mine"), { hidden: true });
	wireOf(next).update({ hops: [VIA], cost: 4n });
	old.close();
}

/** The tokens one session issued, each carried as its own bytes. */
class Tokens {
	readonly ended = new Signal(0);
	#issued = new Map<Credential, Uint8Array>();

	issue(value: string): Credential {
		const token: Credential = {
			grant: new Signal<Grant | undefined>(undefined),
			closed: new Once<Error | null>(),
			answered: Promise.resolve(),
			close: () => {
				this.#issued.delete(token);
				this.ended.update((n) => n + 1);
			},
		};
		this.#issued.set(token, new TextEncoder().encode(value));
		return token;
	}

	carried(token: Credential | undefined): Uint8Array | undefined {
		return token && this.#issued.get(token);
	}
}

/** Record the token each PUBLISH_NAMESPACE and REQUEST_UPDATE carries, as text. */
function carriedTokens() {
	const sent: (string | undefined)[] = [];
	const text = (token?: Uint8Array) => (token ? new TextDecoder().decode(token) : undefined);
	const advertise = PublishNamespace.prototype.encode;
	const update = PublishNamespaceUpdate.prototype.encode;
	const spies = [
		spyOn(PublishNamespace.prototype, "encode").mockImplementation(function (this: PublishNamespace, w, v) {
			sent.push(text(this.token));
			return advertise.call(this, w, v);
		}),
		spyOn(PublishNamespaceUpdate.prototype, "encode").mockImplementation(function (
			this: PublishNamespaceUpdate,
			w,
			v,
		) {
			sent.push(text(this.token));
			return update.call(this, w, v);
		}),
	];
	return {
		sent,
		restore: () => {
			for (const spy of spies) spy.mockRestore();
		},
	};
}

/**
 * A route's token rides its PUBLISH_NAMESPACE, and swapping it renews the request in
 * place: one REQUEST_UPDATE carrying only the new token. Mirrors the Rust publisher.
 */
test("swapping a route's token is one REQUEST_UPDATE carrying it", async () => {
	const tokens = new Tokens();
	const { clock, pub, origin, streams, close } = clustered(false, tokens);
	const { sent, restore } = carriedTokens();
	try {
		const broadcast = origin.route(Path.from("mine"), { hidden: true });
		wireOf(broadcast).update({ hops: [VIA], cost: 4n, auth: tokens.issue("first") });
		void pub.runPublishNamespaces();

		const stream = await take(clock, streams);
		await acceptClustered(stream);
		expect(sent).toEqual(["first"]);

		wireOf(broadcast).update({ hops: [VIA], cost: 4n, auth: tokens.issue("second") });
		expect(await readUpdate(stream)).toEqual({ hops: undefined, cost: undefined });
		await acceptPublishNamespace(stream);
		expect(sent).toEqual(["first", "second"]);
		expect(streams).toHaveLength(0);
	} finally {
		restore();
		close();
	}
});

/** A token another session issued is never carried, so swapping between two sends nothing. */
test("a foreign route token is not carried", async () => {
	const foreign = new Tokens();
	const { clock, pub, origin, streams, close } = clustered(false, new Tokens());
	const { sent, restore } = carriedTokens();
	try {
		const broadcast = origin.route(Path.from("mine"), { hidden: true });
		wireOf(broadcast).update({ hops: [VIA], cost: 4n, auth: foreign.issue("first") });
		void pub.runPublishNamespaces();

		const stream = await take(clock, streams);
		await acceptClustered(stream);
		wireOf(broadcast).update({ hops: [VIA], cost: 4n, auth: foreign.issue("second") });
		const more = watch(stream.reader.u53());
		await clock.advance(Duration.ZERO);
		expect(more.state).toBe("pending");
		expect(sent).toEqual([undefined]);
	} finally {
		restore();
		close();
	}
});

/** REQUEST_UPDATE cannot name a token on a request that had none, so the request restarts. */
test("naming a token on an unnamed request makes it again", async () => {
	const tokens = new Tokens();
	const { clock, pub, origin, streams, close } = clustered(false, tokens);
	const { sent, restore } = carriedTokens();
	try {
		const broadcast = origin.route(Path.from("mine"), { hidden: true });
		wireOf(broadcast).update({ hops: [VIA], cost: 4n });
		void pub.runPublishNamespaces();

		const old = await take(clock, streams);
		await acceptClustered(old);
		wireOf(broadcast).update({ hops: [VIA], cost: 4n, auth: tokens.issue("first") });

		expect(await old.reader.done().catch(error)).toMatchObject({ code: StreamCode.Cancel });
		await acceptClustered(await take(clock, streams));
		expect(sent).toEqual([undefined, "first"]);
	} finally {
		restore();
		close();
	}
});

/** Closing a route's token drops it from the request, which REQUEST_UPDATE cannot do. */
test("closing a route's token makes its request again without it", async () => {
	const tokens = new Tokens();
	const { clock, pub, origin, streams, close } = clustered(false, tokens);
	const { sent, restore } = carriedTokens();
	try {
		const broadcast = origin.route(Path.from("mine"), { hidden: true });
		const token = tokens.issue("first");
		wireOf(broadcast).update({ hops: [VIA], cost: 4n, auth: token });
		void pub.runPublishNamespaces();

		const old = await take(clock, streams);
		await acceptClustered(old);
		token.close();

		expect(await old.reader.done().catch(error)).toMatchObject({ code: StreamCode.Cancel });
		await acceptClustered(await take(clock, streams));
		expect(sent).toEqual(["first", undefined]);
	} finally {
		restore();
		close();
	}
});

test("a republish withdraws the PUBLISH_NAMESPACE and advertises again", async () => {
	const { clock, pub, origin, streams, close } = clustered();
	try {
		const broadcastRoute = origin.route(Path.from("mine"), { hidden: true });
		const broadcast = broadcastRoute.broadcast;
		wireOf(broadcastRoute).update({ hops: [VIA], cost: 4n });
		void pub.runPublishNamespaces();

		const old = await take(clock, streams);
		await acceptClustered(old);

		republish(origin, broadcast);

		// Draft-18+ withdraws by cancelling the request, never a FIN.
		expect(await old.reader.done().catch(error)).toMatchObject({ code: StreamCode.Cancel });
		const next = await take(clock, streams);
		expect(await acceptClustered(next)).toMatchObject({ cost: 4n });
	} finally {
		close();
	}
});

test("a republish withdraws the solicited NAMESPACE and sends it again", async () => {
	const { pair, pub, origin, close } = clustered(true);
	try {
		const broadcastRoute = origin.route(Path.from("mine"), { hidden: true });
		const broadcast = broadcastRoute.broadcast;
		wireOf(broadcastRoute).update({ hops: [VIA], cost: 4n });

		const subscription = await Stream.open(pair.client, { version: VERSION });
		const stream = await Stream.accept(pair.server, VERSION);
		if (!stream) throw new Error("the subscription stream was never accepted");
		void pub.runSubscribeNamespace(new SubscribeNamespace({ requestId: 0n, namespace: Path.empty() }), stream);

		expect(await subscription.reader.u53()).toBe(RequestOk.id);
		await RequestOk.decode(subscription.reader, VERSION);
		expect(await subscription.reader.u53()).toBe(SubscribeNamespaceEntry.id);
		await SubscribeNamespaceEntry.decode(subscription.reader, VERSION, CLUSTER);

		republish(origin, broadcast);

		expect(await subscription.reader.u53()).toBe(SubscribeNamespaceEntryDone.id);
		expect((await SubscribeNamespaceEntryDone.decode(subscription.reader, VERSION)).suffix).toBe(Path.from("mine"));
		expect(await subscription.reader.u53()).toBe(SubscribeNamespaceEntry.id);
		expect((await SubscribeNamespaceEntry.decode(subscription.reader, VERSION, CLUSTER)).suffix).toBe(
			Path.from("mine"),
		);
		subscription.close();
	} finally {
		close();
	}
});

/**
 * A REQUEST_ERROR on an update withdraws the advertisement, and the fresh offer that
 * brings it back waits out the interval the peer named, or the first long wait for an
 * interval of 0.
 */
test.each([
	["waits out its retry interval", 10_000n, 9_000],
	["that forbids retrying waits out a long wait of our own", 0n, 4_000],
])("a refused update %s", async (_, retryInterval, quiet) => {
	const { clock, pub, origin, streams, close } = clustered();
	try {
		const broadcast = origin.route(Path.from("mine"), { hidden: true });
		wireOf(broadcast).update({ hops: [VIA], cost: 4n });
		void pub.runPublishNamespaces();

		const stream = await take(clock, streams);
		await acceptClustered(stream);

		wireOf(broadcast).update({ hops: [VIA], cost: 8n });
		await readUpdate(stream);
		await declinePublishNamespace(stream, retryInterval);

		// Our side cancels too, which completes the withdrawal.
		expect(await stream.reader.done().catch(error)).toMatchObject({ code: StreamCode.Cancel });

		// Well past our own backoff, but inside the wait.
		await clock.advance(Duration.millis(quiet));
		expect(streams).toHaveLength(0);

		// Past the wait, the next backoff (at most its ceiling) brings it back.
		await advanceUntil(clock, () => streams.length > 0, 6_500);
		const fresh = await take(clock, streams);
		expect(await acceptClustered(fresh)).toMatchObject({ cost: 8n });
	} finally {
		close();
	}
});

/**
 * A peer that refuses an update and then closes its side races our own withdrawal. The
 * request is gone either way, so the loop keeps the refusal and re-offers the namespace
 * instead of ending.
 */
test("a refused update whose peer closes the request keeps the loop running", async () => {
	const { clock, pub, origin, streams, close } = clustered();
	try {
		const broadcast = origin.route(Path.from("mine"), { hidden: true });
		wireOf(broadcast).update({ hops: [VIA], cost: 4n });
		let failed: unknown;
		void pub.runPublishNamespaces().catch((err: unknown) => {
			failed = err;
		});

		const stream = await take(clock, streams);
		await acceptClustered(stream);

		wireOf(broadcast).update({ hops: [VIA], cost: 8n });
		await readUpdate(stream);
		await declinePublishNamespace(stream, 1n);
		stream.close();

		await advanceUntil(clock, () => streams.length > 0 || failed !== undefined, 10_000);
		expect(failed).toBeUndefined();
		const fresh = await take(clock, streams);
		expect(await acceptClustered(fresh)).toMatchObject({ cost: 8n });
	} finally {
		close();
	}
});

/**
 * One update is outstanding per stream, which is what satisfies MAX_REQUEST_UPDATES
 * without reading it: a change landing while one waits for its answer goes out after.
 */
test("a change while an update is unanswered waits for its answer", async () => {
	const { clock, pub, origin, streams, close } = clustered();
	try {
		const broadcast = origin.route(Path.from("mine"), { hidden: true });
		wireOf(broadcast).update({ hops: [VIA], cost: 4n });
		void pub.runPublishNamespaces();

		const stream = await take(clock, streams);
		await acceptClustered(stream);

		wireOf(broadcast).update({ hops: [VIA], cost: 8n });
		expect(await readUpdate(stream)).toEqual({ hops: undefined, cost: 8n });

		wireOf(broadcast).update({ hops: [VIA], cost: 12n });
		const second = watch(stream.reader.u53());
		await clock.advance(Duration.millis(1_000));
		expect(second.state).toBe("pending");
		expect(streams).toHaveLength(0);

		await acceptPublishNamespace(stream);
		await clock.advance(Duration.ZERO);
		expect(second.state).toBe("resolved");
		expect(second.value).toBe(PublishNamespaceUpdate.id);
		expect((await PublishNamespaceUpdate.decode(stream.reader, VERSION)).update).toEqual({
			hops: undefined,
			cost: 12n,
		});
		await acceptPublishNamespace(stream);
	} finally {
		close();
	}
});

/**
 * From draft 18 an idle advertisement keeps reading, so one the peer ends is offered again.
 * The wait doubles each time, so a peer that ends every advertisement it accepts gets them
 * on a backoff instead of a stream per turn of the loop.
 */
test("an advertisement the peer keeps ending comes back on a growing backoff", async () => {
	const { clock, pub, origin, streams, close } = clustered();
	try {
		wireOf(origin.route(Path.from("mine"), { hidden: true })).update({ hops: [VIA], cost: 4n });
		void pub.runPublishNamespaces();

		let stream = await take(clock, streams);
		for (const wait of [100, 200, 400, 800]) {
			await acceptClustered(stream);
			stream.writer.close();
			await clock.advance(Duration.ZERO);

			// Just short of the wait, nothing has been offered yet.
			await clock.advance(Duration.millis(wait - 50));
			expect(streams).toHaveLength(0);

			await advanceUntil(clock, () => streams.length > 0, 10_000);
			stream = await take(clock, streams);
		}
	} finally {
		close();
	}
});

/**
 * A peer that never answers an update cannot be assumed to hold either price, so the
 * request is dropped and the namespace comes back on a fresh one.
 */
test("an unanswered update drops the request and re-offers the namespace fresh", async () => {
	const { clock, pub, origin, streams, close } = clustered();
	try {
		const broadcast = origin.route(Path.from("mine"), { hidden: true });
		wireOf(broadcast).update({ hops: [VIA], cost: 4n });
		void pub.runPublishNamespaces();

		const stream = await take(clock, streams);
		await acceptClustered(stream);

		wireOf(broadcast).update({ hops: [VIA], cost: 8n });
		await readUpdate(stream);
		const reset = watch(stream.reader.u53());

		await clock.advance(Duration.millis(9_900));
		expect(reset.state).toBe("pending");
		expect(streams).toHaveLength(0);

		// The timeout resets the request, then the retry offers it on a new one.
		await clock.advance(Duration.millis(100));
		expect(reset.state).toBe("rejected");
		await advanceUntil(clock, () => streams.length > 0, 200);
		const fresh = await take(clock, streams);
		expect(await acceptClustered(fresh)).toMatchObject({ cost: 8n });
	} finally {
		close();
	}
});

/**
 * MoQ Cluster carries one static cost, and nothing at all without it, so a route change
 * the peer cannot see must not withdraw and advertise the namespace again.
 */
test.each([
	["an unchanged price with Cluster", toHop(9n)],
	["any re-price without Cluster", undefined],
])("%s sends nothing", async (_, peer) => {
	using clock = manual();
	const self: Hop = toHop(7n);
	const pair = createMockTransportPair(ALPN.DRAFT_18);
	const { pub, origin } = publisher(pair.server, { cluster: { self, peer } });
	const broadcast = origin.route(Path.from("mine"), { cost: 4n });
	void pub.runPublishNamespaces();

	const stream = await nextStream(pair.client);
	expect(await stream.reader.u53()).toBe(PublishNamespace.id);
	const msg = await PublishNamespace.decode(stream.reader, VERSION, { cluster: peer !== undefined });
	expect(msg.trackNamespace).toBe(Path.from("mine"));
	await acceptPublishNamespace(stream);

	broadcast.setCost(peer === undefined ? 8n : 4n);
	await noStream(pair.client, clock);

	origin.close();
});

test("subscription completion sends PUBLISH_DONE on every supported draft", async () => {
	const versions = [Version.DRAFT_18, Version.DRAFT_20, Version.DRAFT_22, Version.DRAFT_23] as const;

	for (const version of versions) {
		// A revocation bridged from upstream keeps its meaning: UNAUTHORIZED, not INTERNAL_ERROR.
		for (const [abort, status] of [
			[undefined, 0x2],
			[new Error("failed"), 0x0],
			[unauthorized("test"), 0x1],
			// Draft-23 registers EXPIRED_AUTH_TOKEN for an expired token; earlier drafts say UNAUTHORIZED.
			[new SessionError(SessionCode.Expired), version === Version.DRAFT_23 ? 0x7 : 0x1],
			// So does a malformed upstream: MALFORMED_TRACK, so the subscriber can tell it from a bug here.
			[new StreamError(StreamCode.MalformedTrack), 0x12],
		] as const) {
			const pair = createMockTransportPair(ALPN.DRAFT_18);
			const session = new NativeSession(pair.server, version, true);
			const path = Path.from("test");
			const { pub, origin } = publisher(pair.server, { session });
			const broadcast = publish(origin, path);
			const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));

			const client = await Stream.open(pair.client, { version });
			const server = await Stream.accept(pair.server, version);
			if (!server) throw new Error("publisher never accepted the subscribe stream");

			const requestId = 7n;
			const running = pub.runSubscribe(
				new Subscribe({ requestId, trackNamespace: path, trackName: "video", subscriberPriority: 0 }),
				server,
			);

			expect(await client.reader.u53()).toBe(SubscribeOk.id);
			await SubscribeOk.decode(client.reader, version);
			if (abort) hooks.abortTrack(track, abort);
			else {
				track.finish();
				track.close();
			}

			expect(await client.reader.u53()).toBe(PublishDone.id);
			const done = await PublishDone.decode(client.reader, version);
			expect(done.statusCode).toBe(status);

			await running;
			client.close();
			broadcast.close();
			origin.close();
		}
	}
});

/** Draft-22 is the only version whose Location Filters and fills the publisher acts on. */
const V22 = Version.DRAFT_22;

/** The PUBLISH_DONE status for a subscription the track itself ended. */
const TRACK_ENDED_STATUS = 0x2;

/** A group stream the publisher opened, decoded down to its objects. */
/** The END_OF_GROUP object status. */
const END_OF_GROUP = 3;

interface ServedGroup {
	/** The group's sequence number. */
	sequence: bigint;
	/** Whether the header claimed the stream starts at the group's first object. */
	firstObject: boolean;
	/** Whether the stream ended with an explicit END_OF_GROUP; the header never claims one. */
	endOfGroup: boolean;
	/** Each object's absolute id (reconstructed from its delta) and payload. */
	objects: { id: number; payload: string }[];
	/** The Prior Group ID Gap each object carried, by object id, when any did. */
	gaps?: Map<number, bigint>;
}

/** A fill's fetch stream, decoded down to its objects. */
interface ServedFill {
	/** The request id the FETCH_HEADER named, when it survived a reset. */
	requestId?: bigint;
	/**
	 * Each object's group, absolute id, and payload, and each End of Range's group and id
	 * with `end <reason in hex>` for its payload.
	 */
	objects: { group: number; id: number; payload: string }[];
	/**
	 * The error the stream ended with, when the publisher reset it instead of finishing.
	 *
	 * Carried rather than reduced to a flag so a test can assert *why* the publisher gave
	 * up: a reset arrives here as the reason the publisher chose, so a decoder failure in
	 * this helper cannot pass for one.
	 */
	reset?: Error;
}

/** The subprotocol each draft negotiates, so the mock pair names the version under test. */
const ALPNS: Record<IetfVersion, string> = {
	[Version.DRAFT_18]: ALPN.DRAFT_18,
	[Version.DRAFT_20]: ALPN.DRAFT_20,
	[Version.DRAFT_22]: ALPN.DRAFT_22,
	[Version.DRAFT_23]: ALPN.DRAFT_23,
};
/** Every draft, labelled by its ALPN, for behavior that must not depend on the draft. */
const EVERY_DRAFT = IETF_VERSIONS.map((version) => [ALPNS[version], version] as const);

/**
 * A publisher serving one broadcast over `version` (draft-22 unless a test says otherwise),
 * with the subscribe stream already open.
 *
 * The uni reader is taken up front: a group stream opened before the test asks for one still
 * queues, but taking the reader late races the publisher rather than the test.
 */
function fixture(
	version: IetfVersion = V22,
	grant?: Signal<Grant | undefined>,
	pair = createMockTransportPair(ALPNS[version]),
	routed = false,
): {
	pair: ReturnType<typeof createMockTransportPair>;
	pub: Publisher;
	broadcast: BroadcastProducer;
	uni: ReadableStreamDefaultReader<ReadableStream<Uint8Array>>;
	version: IetfVersion;
	close: () => void;
} {
	const session = new NativeSession(pair.server, version, false);
	const { pub, origin } = publisher(pair.server, { session, grant });
	let broadcast: BroadcastProducer;
	let front: Front | undefined;
	if (routed) {
		// Served through a front, so every subscriber is a resume reader over its route copies.
		broadcast = new BroadcastProducer();
		front = new Front();
		front.serve(broadcast.consume());
		const dynamic = origin.claim(Path.from("test"));
		void (async () => {
			for await (const request of dynamic.requested()) request.serve(front.consumer);
		})();
	} else {
		broadcast = publish(origin, Path.from("test"));
	}
	const uni = pair.client.incomingUnidirectionalStreams.getReader() as ReadableStreamDefaultReader<
		ReadableStream<Uint8Array>
	>;

	return {
		pair,
		pub,
		broadcast,
		uni,
		version,
		close: () => {
			uni.releaseLock();
			front?.consumer.close();
			origin.close();
		},
	};
}

/** Write `frames` numbered payloads into a new closed group. */
function writeGroup(track: TrackProducer, frames: number): void {
	const group = hooks.appendNext(track);
	for (let i = 0; i < frames; i++) {
		// Stamped at its key, so groups start in key order.
		group.writeFrame({
			payload: new TextEncoder().encode(`${group.start}.${i}`),
			timestamp: Timestamp.fromMillis(Number(group.start)),
		});
	}
	group.finish();
}

/** Send `msg` on a fresh subscribe stream and read the publisher's SUBSCRIBE_OK. */
async function runSubscribe(
	fx: ReturnType<typeof fixture>,
	msg: Subscribe,
): Promise<{ client: Stream; ok: SubscribeOk }> {
	const client = await Stream.open(fx.pair.client, { version: fx.version });
	const server = await Stream.accept(fx.pair.server, fx.version);
	if (!server) throw new Error("publisher never accepted the subscribe stream");

	void fx.pub.runSubscribe(msg, server);

	expect(await client.reader.u53()).toBe(SubscribeOk.id);
	return { client, ok: await SubscribeOk.decode(client.reader, fx.version) };
}

/** Take the next uni stream the publisher opens. */
async function nextUni(
	uni: ReadableStreamDefaultReader<ReadableStream<Uint8Array>>,
): Promise<ReadableStream<Uint8Array>> {
	const next = await uni.read();
	if (next.done) throw new Error("the session ended before the publisher opened a stream");
	return next.value;
}

/** Read a group stream to its end. */
async function readGroup(stream: ReadableStream<Uint8Array> | Reader): Promise<ServedGroup> {
	const reader = stream instanceof Reader ? stream : new Reader(stream, undefined, V22);
	const header = await GroupMessage.decode(reader, V22);

	// Decoded by hand rather than through Frame: a filter that trims a group's head puts the
	// first object's absolute id in the delta, which Frame.decode refuses on principle.
	expect(header.flags.hasEnd).toBe(false);
	const objects: { id: number; payload: string }[] = [];
	const gaps = new Map<number, bigint>();
	let id = 0;
	let first = true;
	let endOfGroup = false;
	while (!(await reader.done())) {
		expect(endOfGroup).toBe(false);
		const delta = await reader.u53();
		id = first ? delta : id + delta + 1;
		first = false;
		if (header.flags.hasExtensions) {
			const properties = await reader.read(await reader.u53());
			const gap = new Cursor(properties, reader.version).exact(
				properties.byteLength,
				decodeObjectProperties,
			).groupGap;
			if (gap !== undefined) gaps.set(id, gap);
		}
		const size = await reader.u53();
		if (size === 0) {
			const status = await reader.u53();
			if (status === END_OF_GROUP) {
				endOfGroup = true;
				continue;
			}
			expect(status).toBe(0);
		}
		const payload = await reader.read(size);
		objects.push({ id, payload: new TextDecoder().decode(payload) });
	}

	return {
		sequence: header.groupId,
		firstObject: header.flags.firstObject,
		endOfGroup,
		objects,
		gaps: gaps.size > 0 ? gaps : undefined,
	};
}

/** Read a stream carrying only an END_OF_TRACK object, returning the group it names. */
async function readEndOfTrack(stream: ReadableStream<Uint8Array>): Promise<bigint> {
	const reader = new Reader(stream, undefined, V22);
	const header = await GroupMessage.decode(reader, V22);
	expect(header.flags.hasEnd).toBe(false);
	const frame = await reader.decode((c) => Frame.decode(c, header.flags));
	expect(frame.endOfTrack).toBe(true);
	expect(await reader.done()).toBe(true);
	return header.groupId;
}

/**
 * Read a fill's fetch stream to its end, reporting a reset rather than throwing.
 *
 * A reset discards data the peer has not acknowledged, so a refused fill may lose its
 * FETCH_HEADER along with the rest: the request id is only reported when it arrived.
 */
async function readFill(
	stream: ReadableStream<Uint8Array> | Reader,
	order: "ascending" | "descending" = "descending",
): Promise<ServedFill> {
	const reader = stream instanceof Reader ? stream : new Reader(stream, undefined, V22);
	const objects: { group: number; id: number; payload: string }[] = [];
	let group = 0;
	let id = 0;

	// Guarded on its own, so the assertion below lands outside every catch. Folding it into
	// the object loop's would report a wrong stream type as a publisher reset.
	let header: { type: number; requestId: bigint } | undefined;
	try {
		const type = await reader.u53();
		header = { type, requestId: (await FetchHeader.decode(reader, V22)).requestId };
	} catch (err) {
		return { objects, reset: error(err) };
	}
	expect(header.type).toBe(FetchHeader.type);
	const requestId = header.requestId;

	try {
		while (!(await reader.done())) {
			const flags = await reader.u53();
			// Absolute ids, and nothing after them.
			if (flags >= 0x80) {
				group = Number(await reader.u62());
				id = Number(await reader.u62());
				objects.push({ group, id, payload: `end ${flags.toString(16)}` });
				continue;
			}
			if (flags & 0x08) {
				const value = await reader.u53();
				group = objects.length === 0 ? value : order === "ascending" ? group + value + 1 : group - value - 1;
			}
			if (flags & 0x04) {
				id = await reader.u53();
			} else {
				id += 1;
			}
			if (flags & 0x10) await reader.u8();
			if (flags & 0x20) await reader.read(await reader.u53());
			const payload = await reader.read(await reader.u53());
			objects.push({ group, id, payload: new TextDecoder().decode(payload) });
		}
	} catch (err) {
		return { requestId, objects, reset: error(err) };
	}

	return { requestId, objects, reset: undefined };
}

/**
 * An absolute filter names the objects it wants, so the boundary groups are trimmed to it
 * and the groups outside it are never opened. The first object written carries its absolute
 * id, or the subscriber would read a silently renumbered group, and a capped tail does not
 * claim END_OF_GROUP, or the subscriber would think the group ended at the cap.
 */
test("draft-22: an absolute filter trims the range it serves", async () => {
	using clock = manual();
	const fx = fixture();
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	for (let i = 0; i < 4; i++) writeGroup(track, 3);

	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 7n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 0,
			groupOrder: "ascending",
			filter: { kind: "absolute", startGroup: 1n, startObject: 1n, endGroup: 2n, endObject: 0n },
		}),
	);

	try {
		// The request forwarded upstream carries the model's exclusive end, one past the
		// filter's inclusive last group.
		expect(track.subscription.peek()).toMatchObject({
			ranges: [{ start: 1n, end: 2n }],
		});

		const first = await nextUni(fx.uni);
		expect(await readGroup(first)).toEqual({
			sequence: 1n,
			// The head was trimmed, so the stream does not start at the group's first object.
			firstObject: false,
			endOfGroup: true,
			objects: [
				{ id: 1, payload: "1.1" },
				{ id: 2, payload: "1.2" },
			],
		});

		const second = await nextUni(fx.uni);
		expect(await readGroup(second)).toEqual({
			sequence: 2n,
			firstObject: true,
			// The filter ends at object 0 of 3, so the stream stops before the group does.
			endOfGroup: false,
			objects: [{ id: 0, payload: "2.0" }],
		});

		// Groups 0 and 3 are outside the range, so nothing more is opened.
		expect(await opens(fx.uni.read(), clock)).toBe(false);
	} finally {
		fx.close();
		client.close();
	}
});

/**
 * A filter starting past a finished group's end serves none of it and names no end either:
 * END_OF_GROUP goes one past the group's real last object, which the filter skipped, as in
 * Rust's `end_object`.
 */
test("draft-22: a filter starting past a group's end claims no END_OF_GROUP", async () => {
	const fx = fixture();
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	writeGroup(track, 2);
	writeGroup(track, 2);

	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 7n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 0,
			groupOrder: "ascending",
			filter: { kind: "absolute", startGroup: 0n, startObject: 5n, endGroup: 1n, endObject: 0n },
		}),
	);

	try {
		const served = await readGroup(await nextUni(fx.uni));
		expect(served).toEqual({ sequence: 0n, firstObject: false, endOfGroup: false, objects: [] });
	} finally {
		fx.close();
		client.close();
	}
});

/** An absolute filter has a fixed start, so its SUBSCRIBE is no join even over the refresh ratio. */
test("draft-22: an absolute subscribe is no join", async () => {
	const fx = fixture();
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI, refresh: { ratio: 0 } }));
	writeGroup(track, 3);

	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 7n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 0,
			filter: { kind: "absolute", startGroup: 0n, startObject: 0n },
		}),
	);

	try {
		expect(hooks.demandAsked(track.demand()).peek()).toBeUndefined();
	} finally {
		fx.close();
		client.close();
	}
});

/**
 * A filterless SUBSCRIBE without a fill joins the latest group, as a relay cache always served
 * one; only an absolute start from group 0 replays the groups before it. Ascending order sends
 * history first, so the first stream tells them apart.
 */
test.each(IETF_VERSIONS)("version %d: only an absolute start replays history", async (version) => {
	// Bounded, since draft 20 spells an open {0, 0} as no filter at all.
	const zero: Filter.Filter = { kind: "absolute", startGroup: 0n, startObject: 0n, endGroup: 1n };
	for (const [filter, expected] of [
		[{ kind: "unfiltered" }, [1n]],
		[zero, [0n, 1n]],
	] as const) {
		const fx = fixture(version);
		// Unlimited max age, so the first group is still served once its successor exists.
		const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
		writeGroup(track, 1);
		writeGroup(track, 1);

		const { client } = await runSubscribe(
			fx,
			new Subscribe({
				requestId: 7n,
				trackNamespace: Path.from("test"),
				trackName: "video",
				subscriberPriority: 0,
				groupOrder: "ascending",
				filter,
			}),
		);

		try {
			const served: bigint[] = [];
			for (const _ of expected) {
				const stream = await nextUni(fx.uni);
				served.push((await GroupMessage.decode(new Reader(stream, undefined, version), version)).groupId);
			}
			expect(served).toEqual([...expected]);
		} finally {
			fx.close();
			client.close();
		}
	}
});

test("a timed fill includes GROUP_FIN at the largest safe integer", async () => {
	const fx = fixture();
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	const end = BigInt(Number.MAX_SAFE_INTEGER);
	hooks.createEmpty(track, 0n).finishAt(end);
	const { client, ok } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 7n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 0,
			filter: { kind: "nextObject" },
			fill: { filter: { kind: "relative", groups: 1n }, rangeFilters: false },
		}),
	);
	try {
		expect(ok.largest).toEqual({ groupId: 0n, objectId: end });
		expect((await readFill(await nextUni(fx.uni))).objects).toEqual([
			{ group: 0, id: Number.MAX_SAFE_INTEGER, payload: "" },
		]);
	} finally {
		client.close();
		fx.close();
	}
});

test("the cached Largest Object keeps every bit of GROUP_FIN", () => {
	const fx = fixture();
	try {
		const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
		const end = 9007199254740993n;
		hooks.createEmpty(track, 0n).finishAt(end);
		expect(hooks.cachedLargest(track, Timescale.MILLI)).toEqual({ groupId: 0n, objectId: end });
	} finally {
		fx.close();
	}
});

/**
 * The draft's own current-group join: a Next Object subscription for the live tail, plus a
 * StartGroup=1 fill for the head already published. The two must meet exactly, so the head
 * arrives once, on the fetch stream, and the subscription picks up at the next object.
 */
test.each(["nextObject", "unfiltered"] as const)(
	"draft-22: a %s fill serves the current group head once",
	async (kind) => {
		const fx = fixture();
		const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));

		writeGroup(track, 1);
		const group = hooks.appendNext(track);
		for (let i = 0; i < 2; i++) {
			group.writeFrame({
				payload: new TextEncoder().encode(`1.${i}`),
				timestamp: Timestamp.fromMillis(Number(group.start) + i),
			});
		}

		const { client, ok } = await runSubscribe(
			fx,
			new Subscribe({
				requestId: 7n,
				trackNamespace: Path.from("test"),
				trackName: "video",
				subscriberPriority: 0,
				filter: { kind },
				fill: { filter: { kind: "relative", groups: 1n }, rangeFilters: false },
			}),
		);

		try {
			// A fill-requesting subscriber sizes its backfill against this.
			expect(ok.largest).toEqual({ groupId: 1n, objectId: 1n });

			const fill = await nextUni(fx.uni);
			expect(await readFill(fill)).toEqual({
				requestId: 7n,
				objects: [
					{ group: 1, id: 0, payload: "1.0" },
					{ group: 1, id: 1, payload: "1.1" },
				],
				reset: undefined,
			});

			// Everything past the snapshot belongs to the subscription, not the fill.
			group.writeFrame({
				payload: new TextEncoder().encode("1.2"),
				timestamp: Timestamp.fromMillis(Number(group.start) + 2),
			});
			group.finish();

			const live = await nextUni(fx.uni);
			expect(await readGroup(live)).toEqual({
				sequence: 1n,
				firstObject: false,
				endOfGroup: true,
				objects: [{ id: 2, payload: "1.2" }],
			});
		} finally {
			fx.close();
			client.close();
		}
	},
);

test("draft-22: a fill never rewinds an absolute live join", async () => {
	const fx = fixture();
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	writeGroup(track, 2);
	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 7n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 0,
			filter: { kind: "absolute", startGroup: 1n, startObject: 0n },
			fill: { filter: { kind: "relative", groups: 1n }, rangeFilters: false },
		}),
	);
	try {
		const fill = await nextUni(fx.uni);
		expect((await readFill(fill)).objects).toEqual([
			{ group: 0, id: 0, payload: "0.0" },
			{ group: 0, id: 1, payload: "0.1" },
		]);
		const group = hooks.appendNext(track);
		group.writeFrame({
			payload: new TextEncoder().encode("1.0"),
			timestamp: Timestamp.fromMillis(Number(group.start)),
		});
		group.finish();
		const live = await nextUni(fx.uni);
		expect(await readGroup(live)).toEqual({
			sequence: 1n,
			firstObject: true,
			endOfGroup: true,
			objects: [{ id: 0, payload: "1.0" }],
		});
	} finally {
		client.close();
		fx.close();
	}
});

/**
 * A group that outgrows its cache sheds its front. A Next Object subscriber joining that group
 * receives Evicted rather than an arbitrary tail.
 */
test("draft-22: an open group with a shed front refuses a tail join", async () => {
	const fx = fixture();
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));

	const group = hooks.appendNext(track);
	for (let i = 0; i < 40; i++) {
		group.writeFrame({
			payload: new Uint8Array(1024 * 1024),
			timestamp: Timestamp.fromMillis(Number(group.start) + i),
		});
	}

	const { client, ok } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 7n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 0,
			filter: { kind: "nextObject" },
		}),
	);

	try {
		expect(ok.largest).toEqual({ groupId: 0n, objectId: 39n });

		const live = await nextUni(fx.uni);
		await expect(readGroup(live)).rejects.toBeDefined();
	} finally {
		fx.close();
		client.close();
	}
});

/**
 * An absolute filter naming one group with `startObject` above `endObject` selects nothing.
 * Nothing rejects it on the wire, so the serving loop has to recognize the empty range and
 * end the stream, rather than waiting on a start object the range itself excludes.
 */
test("draft-22: a backwards range within one group serves nothing and ends the stream", async () => {
	const fx = fixture();
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));

	// Deliberately left open: a hang here would outlive the group rather than end with it.
	const group = hooks.appendNext(track);
	for (let i = 0; i < 3; i++) {
		group.writeFrame({ payload: new TextEncoder().encode(`0.${i}`), timestamp: Timestamp.now() });
	}

	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 7n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 0,
			filter: { kind: "absolute", startGroup: 0n, startObject: 5n, endGroup: 0n, endObject: 2n },
		}),
	);

	try {
		const served = await nextUni(fx.uni);
		expect(await readGroup(served)).toEqual({ sequence: 0n, firstObject: false, endOfGroup: false, objects: [] });
	} finally {
		fx.close();
		client.close();
	}
});

test.each(["ascending", "descending"] as const)("draft-22: a wider fill is refused in %s order", async (order) => {
	const fx = fixture();
	// No max age: group 9 is served live, and a zero budget would give it up mid-write once the
	// live group supersedes it, racing this test's read of the refused fill.
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	for (const key of [0n, 3n, 9n]) {
		const group = hooks.createEmpty(track, key);
		for (let i = 0; i < 2; i++)
			group.writeFrame({
				payload: new TextEncoder().encode(`${key}.${i}`),
				timestamp: Timestamp.fromMillis(Number(key)),
			});
		group.finish();
	}

	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 7n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 0,
			filter: { kind: "nextObject" },
			fill: { filter: { kind: "unfiltered" }, groupOrder: order, rangeFilters: false },
		}),
	);

	try {
		const fill = await nextUni(fx.uni);
		const served = await readFill(fill, order);
		expect(served.reset).toBeInstanceOf(StreamError);
		expect(served.objects).toEqual([]);
		const live = hooks.appendNext(track);
		live.writeFrame({
			payload: new TextEncoder().encode("live"),
			timestamp: Timestamp.fromMillis(Number(live.start)),
		});
		live.finish();
		const objects = [];
		while (objects.length === 0) {
			const stream = await nextUni(fx.uni);
			objects.push(...(await readGroup(stream)).objects);
		}
		expect(objects).toEqual([{ id: 0, payload: "live" }]);
	} finally {
		fx.close();
		client.close();
	}
});

/** A fill against a track with nothing published has an empty range: no stream is owed. */
test("draft-22: an empty track opens no fill stream", async () => {
	using clock = manual();
	const fx = fixture();
	defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));

	const { client, ok } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 7n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 0,
			filter: { kind: "nextObject" },
			fill: { filter: { kind: "relative", groups: 1n }, rangeFilters: false },
		}),
	);

	try {
		expect(ok.largest).toBeUndefined();
		expect(await opens(fx.uni.read(), clock)).toBe(false);
	} finally {
		fx.close();
		client.close();
	}
});

/**
 * Subscribe over `version` to a track whose live edge is object 3 of group 5, and report the
 * Largest Location the SUBSCRIBE_OK advertised.
 */
async function subscribeOkLargest(version: IetfVersion): Promise<SubscribeOk["largest"]> {
	const fx = fixture(version);
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));

	const group = hooks.createEmpty(track, 5n);
	for (let i = 0; i < 4; i++) {
		group.writeFrame({
			payload: new TextEncoder().encode(`5.${i}`),
			timestamp: Timestamp.fromMillis(Number(group.start) + i),
		});
	}
	group.finish();

	const { client, ok } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 7n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 0,
			filter: { kind: "unfiltered" },
		}),
	);

	try {
		return ok.largest;
	} finally {
		fx.close();
		client.close();
	}
}

/** A Next Object subscription starts just after LARGEST_OBJECT on every draft. */
test("LARGEST_OBJECT is the live edge", async () => {
	for (const version of IETF_VERSIONS) {
		expect(await subscribeOkLargest(version)).toEqual({ groupId: 5n, objectId: 3n });
	}
});

/**
 * A draft-18 subscription that joined partway through a group leaves that group's head to its
 * joining FETCH even once an update widens its range below the join: the subscriber already
 * reads the head there. The FETCH arrives before the joined group does, so it reads the group
 * through the track's source rather than refusing it. Mirrors the Rust
 * `a_widening_update_leaves_the_joined_head_to_the_joining_fetch`.
 */
test("draft-18: a widening update leaves the joined head to the joining FETCH", async () => {
	using clock = manual();
	const fx = fixture(Version.DRAFT_18);
	const track = defined(fx.broadcast.createTrack("video"));
	// A handler leaves a fetched group past the newest unanswered until it is written.
	const requests = track.requests();
	const write = (group: ReturnType<typeof hooks.createEmpty>, count: number) => {
		for (let index = 0; index < count; index++) {
			group.writeFrame({
				payload: new TextEncoder().encode(`${group.start}.${index}`),
				timestamp: Timestamp.unscaled(group.start),
			});
		}
		group.finish();
	};
	write(hooks.createEmpty(track, 0n), 1);
	// Largest names object 0 of a group that has yet to land.
	hooks.reportedLargest(track, { group: 1n, frame: 0 }, false);
	const { client, ok } = await runSubscribe(fx, nextObject());
	try {
		expect(ok.largest).toEqual({ groupId: 1n, objectId: 0n });
		const parameters = new Parameters();
		parameters.subscriptionFilter = { kind: "unfiltered" };
		await client.writer.u53(SubscribeUpdate.id);
		await new SubscribeUpdate({ requestId: 4n, parameters }).encode(client.writer, fx.version);
		expect(await client.reader.u53()).toBe(RequestOk.id);
		await RequestOk.decode(client.reader, fx.version);

		const request = fetchRequest(fx, joinHead);
		// The FETCH waits on the group through the track's source, not refused as missing.
		expect(await settlesWithin(request.task, clock)).toBeFalse();
		write(hooks.createEmpty(track, 1n), 2);
		await request.task;
		const wire = request.wire();
		expect(await wire.u53()).toBe(FetchOk.id);
		expect((await FetchOk.decode(wire, fx.version)).endLocation).toEqual({ group: 1n, object: 1n });

		// The widened subscription serves group 0 whole and group 1 past the head; the FETCH, the head.
		const firsts = new Map<bigint, number>();
		let fetched: ServedFill | undefined;
		for (let streams = 0; streams < 3; streams++) {
			const reader = new Reader(await nextUni(fx.uni), undefined, fx.version);
			if ((await reader.peekU62()) === BigInt(FetchHeader.type)) {
				fetched = await readFill(reader, "ascending");
				continue;
			}
			const header = await GroupMessage.decode(reader, fx.version);
			expect(firsts.has(header.groupId)).toBeFalse();
			// The first Object ID delta is its absolute Object ID.
			firsts.set(header.groupId, header.flags.firstObject ? 0 : await reader.u53());
		}
		expect(Object.fromEntries(firsts)).toEqual({ 0: 0, 1: 1 });
		expect(fetched).toEqual({ requestId: 2n, objects: [{ group: 1, id: 0, payload: "1.0" }], reset: undefined });
	} finally {
		client.close();
		requests.close();
		track.finish();
		track.close();
		fx.close();
	}
});

/** INCLUDE_PROPERTIES=0 opts the response out of Track Properties; Object IDs stay timestamps either way. */
test.each([
	[ALPN.DRAFT_20, Version.DRAFT_20],
	[ALPN.DRAFT_22, Version.DRAFT_22],
	[ALPN.DRAFT_23, Version.DRAFT_23],
] as const)("%s: opt-out omits the Track Properties", async (_alpn, version) => {
	for (const propertiesWanted of [true, false]) {
		const fx = fixture(version);
		const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));

		const { client, ok } = await runSubscribe(
			fx,
			new Subscribe({
				requestId: 7n,
				trackNamespace: Path.from("test"),
				trackName: "video",
				subscriberPriority: 0,
				propertiesWanted,
			}),
		);

		expect(ok.properties.timescale !== undefined).toBe(propertiesWanted);
		expect(ok.properties.groupOrder !== undefined).toBe(propertiesWanted);

		writeGroup(track, 1);

		const served = await nextUni(fx.uni);
		const reader = new Reader(served, undefined, version);
		const header = await GroupMessage.decode(reader, version);
		// A timed track's groups carry properties for TIMESTAMP_TIE on every draft.
		expect(header.flags.hasExtensions).toBe(true);

		await reader.u53(); // object id delta
		expect(await reader.u53()).toBe(0); // empty properties block
		expect(await reader.read(await reader.u53())).toEqual(new TextEncoder().encode("0.0"));

		fx.close();
		client.close();
	}
});

/**
 * Through draft-15 SUBSCRIBE_OK restates the order the subscription is served in; later
 * drafts announce the publisher's default, newest first.
 */
test.each([[Version.DRAFT_18, GroupOrder.Descending]] as const)(
	"%s: SUBSCRIBE_OK announces the served order",
	async (version, announced) => {
		const fx = fixture(version);
		defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));

		const { client, ok } = await runSubscribe(
			fx,
			new Subscribe({
				requestId: 7n,
				trackNamespace: Path.from("test"),
				trackName: "video",
				subscriberPriority: 0,
				groupOrder: "ascending",
			}),
		);
		expect(ok.properties.groupOrder).toBe(announced);

		fx.close();
		client.close();
	},
);

/** A track with units declares TIMESCALE in SUBSCRIBE_OK, the units of its Group IDs, and stamps no object. */
test("a timed track declares TIMESCALE and sends no Timestamp", async () => {
	for (const version of IETF_VERSIONS) {
		const fx = fixture(version);
		const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
		const { client, ok } = await runSubscribe(
			fx,
			new Subscribe({
				requestId: 7n,
				trackNamespace: Path.from("test"),
				trackName: "video",
				subscriberPriority: 0,
			}),
		);

		expect(ok.properties.timescale).toBe(Timescale.MILLI);

		writeGroup(track, 2);
		const served = await readGroup(new Reader(await nextUni(fx.uni), undefined, version));
		expect(served.objects.map((object) => object.payload)).toEqual(["0.0", "0.1"]);
		expect(served.gaps).toBeUndefined();

		fx.close();
		client.close();
	}
});

/**
 * Object 0 of a group names the skip run just below it as its Prior Group ID Gap, whether
 * `skipGroups` declared it or an append past a gap left it.
 */
test.each(["skipGroups", "append"] as const)("our object 0 names the skipped keys below it: %s", async (how) => {
	const fx = fixture();
	const track = defined(fx.broadcast.createTrack("video"));
	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 7n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 0,
			filter: { kind: "absolute", startGroup: 0n, startObject: 0n },
		}),
	);
	try {
		const write = (key: bigint, frames: number) => {
			if (how === "append" && frames === 1) {
				// A scale-less track appends at its frame's key, skipping what it passes.
				track.writeFrame({ payload: new TextEncoder().encode(`${key}.0`), timestamp: Timestamp.unscaled(key) });
				return;
			}
			const group = hooks.createEmpty(track, key);
			for (let i = 0; i < frames; i++) {
				group.writeFrame({
					payload: new TextEncoder().encode(`${key}.${i}`),
					timestamp: Timestamp.unscaled(key),
				});
			}
			group.finish();
		};
		write(0n, 1);
		const first = await readGroup(await nextUni(fx.uni));
		expect(first.sequence).toBe(0n);
		expect(first.gaps).toBeUndefined();

		if (how === "skipGroups") {
			hooks.skipTrackGroups(track, 1n, 4n);
			write(4n, 2);
		} else write(4n, 1);
		const next = await readGroup(await nextUni(fx.uni));
		expect(next.sequence).toBe(4n);
		// Only object 0 carries it.
		expect(next.gaps).toEqual(new Map([[0, 3n]]));
	} finally {
		client.close();
		track.close();
		fx.close();
	}
});

test.each([false, true])("draft-22: exact terminal 5/5 survives group FIN=%s", async (finished) => {
	const fx = fixture();
	const track = defined(fx.broadcast.createTrack("video"));
	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 7n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 0,
			filter: { kind: "absolute", startGroup: 0n, startObject: 0n },
		}),
	);
	try {
		const group = hooks.createEmpty(track, 5n);
		for (let i = 0; i < 5; i++)
			group.writeFrame({ payload: new Uint8Array([i]), timestamp: Timestamp.unscaled(group.start) });
		const uni = await fx.uni.read();
		if (!uni.value) throw new Error("missing group stream");
		const reader = new Reader(uni.value, undefined, V22);
		const header = await GroupMessage.decode(reader, V22);
		expect(header.groupId).toBe(5n);
		for (let i = 0; i < 5; i++) {
			const frame = await reader.decode((c) => Frame.decode(c, header.flags));
			expect(frame.payload).toEqual(new Uint8Array([i]));
		}
		if (finished) {
			group.finish();
			// The group finished before the track named its end, so it claims its own.
			const end = await reader.decode((c) => Frame.decode(c, header.flags));
			expect(end.isObject || end.endOfTrack).toBe(false);
			expect(await reader.done()).toBe(true);
		}
		track.finishAt({ group: 5n, frame: 5 });
		group.finish();
		track.finish();
		track.close();
		if (finished) {
			const marker = await fx.uni.read();
			if (!marker.value) throw new Error("missing terminal stream");
			const end = new Reader(marker.value, undefined, V22);
			const endHeader = await GroupMessage.decode(end, V22);
			expect(endHeader.groupId).toBe(5n);
			expect(endHeader.flags.hasEnd).toBe(false);
			expect(endHeader.flags.firstObject).toBe(false);
			const frame = await end.decode((c) => Frame.decode(c, endHeader.flags));
			expect(frame.endOfTrack).toBe(true);
			expect(frame.idDelta).toBe(5);
			expect(await end.done()).toBe(true);
		} else {
			const frame = await reader.decode((c) => Frame.decode(c, header.flags));
			expect(frame.endOfTrack).toBe(true);
			expect(frame.idDelta).toBe(0);
			expect(await reader.done()).toBe(true);
		}
		expect(await client.reader.u53()).toBe(PublishDone.id);
		expect((await PublishDone.decode(client.reader, V22)).streamCount).toBe(finished ? 2n : 1n);
	} finally {
		fx.close();
		client.close();
	}
});

/** An inline END_OF_TRACK on a stream reset after its FIN may never arrive, so it is resent. */
test("draft-22: an inline terminal reset after its FIN falls back to a standalone marker", async () => {
	const opened: Writer[] = [];
	const tryOpen = Writer.tryOpen.bind(Writer);
	const spy = spyOn(Writer, "tryOpen").mockImplementation(async (...args) => {
		const writer = await tryOpen(...args);
		if (writer) opened.push(writer);
		return writer;
	});
	const fx = fixture();
	const track = defined(fx.broadcast.createTrack("video"));
	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 7n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 0,
			filter: { kind: "absolute", startGroup: 0n, startObject: 0n },
		}),
	);
	try {
		const group = hooks.createEmpty(track, 5n);
		for (let i = 0; i < 5; i++)
			group.writeFrame({ payload: new Uint8Array([i]), timestamp: Timestamp.unscaled(group.start) });
		const uni = await fx.uni.read();
		if (!uni.value) throw new Error("missing group stream");
		const reader = new Reader(uni.value, undefined, V22);
		const header = await GroupMessage.decode(reader, V22);
		for (let i = 0; i < 5; i++) await reader.decode((c) => Frame.decode(c, header.flags));

		// The group stream's close fails once it FINs, like a reset after its FIN.
		const closed = Object.getOwnPropertyDescriptor(Writer.prototype, "closed")?.get;
		if (!closed) throw new Error("Writer.closed is not a getter");
		const stream = opened[0];
		const fin = stream.close.bind(stream);
		let reset = false;
		stream.close = () => {
			reset = true;
			fin();
		};
		Object.defineProperty(stream, "closed", {
			get(this: Writer) {
				return reset ? Promise.reject(new Error("reset after FIN")) : closed.call(this);
			},
		});

		track.finishAt({ group: 5n, frame: 5 });
		group.finish();
		track.finish();
		track.close();

		const inline = await reader.decode((c) => Frame.decode(c, header.flags));
		expect(inline.endOfTrack).toBe(true);
		const marker = await fx.uni.read();
		if (!marker.value) throw new Error("missing standalone terminal stream");
		const end = new Reader(marker.value, undefined, V22);
		const endHeader = await GroupMessage.decode(end, V22);
		expect(endHeader.groupId).toBe(5n);
		const frame = await end.decode((c) => Frame.decode(c, endHeader.flags));
		expect(frame.endOfTrack).toBe(true);
		expect(frame.idDelta).toBe(5);
		expect(await client.reader.u53()).toBe(PublishDone.id);
		expect((await PublishDone.decode(client.reader, V22)).streamCount).toBe(2n);
	} finally {
		spy.mockRestore();
		fx.close();
		client.close();
	}
});

/**
 * A bounded filter does not end the subscription (draft-22 has none), so the publisher
 * keeps serving until the track does. Groups held above the end cannot delay PUBLISH_DONE
 * once the track finishes: the filter is fixed, so its terminal boundary ends serving.
 */
test("draft-22: a clean close past a bounded filter's end still sends PUBLISH_DONE", async () => {
	using clock = manual();
	const fx = fixture();
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	writeGroup(track, 1); // group 0, the whole requested range

	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 7n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 0,
			filter: { kind: "absolute", startGroup: 0n, startObject: 0n, endGroup: 0n },
		}),
	);

	try {
		const served = await nextUni(fx.uni);
		expect((await readGroup(served)).sequence).toBe(0n);

		// Beyond the end, so it is never served, and it must not hold the subscription open.
		writeGroup(track, 1); // group 1
		track.finish();
		track.close();

		expect(await client.reader.u53()).toBe(PublishDone.id);
		const done = await PublishDone.decode(client.reader, V22);
		expect(done.statusCode).toBe(TRACK_ENDED_STATUS);
		// Only the in-range group was ever served: the range stopped short of the track's end,
		// so no END_OF_TRACK claims it.
		expect(done.streamCount).toBe(1n);
		expect(await opens(fx.uni.read(), clock)).toBe(false);
	} finally {
		fx.close();
		client.close();
	}
});

test("draft-22: a bounded filter that reaches the track's end still sends END_OF_TRACK", async () => {
	const fx = fixture();
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	writeGroup(track, 1); // group 0
	writeGroup(track, 1); // group 1, the filter's last and the track's

	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 7n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 0,
			filter: { kind: "absolute", startGroup: 0n, startObject: 0n, endGroup: 1n },
		}),
	);

	try {
		for (let i = 0; i < 2; i++) await readGroup(await nextUni(fx.uni));
		track.finish();
		track.close();

		expect(await client.reader.u53()).toBe(PublishDone.id);
		const done = await PublishDone.decode(client.reader, V22);
		expect(done.statusCode).toBe(TRACK_ENDED_STATUS);
		expect(done.streamCount).toBe(3n);
		expect(await readEndOfTrack(await nextUni(fx.uni))).toBe(2n);
	} finally {
		fx.close();
		client.close();
	}
});

/**
 * A broadcast served through `requested()` resolves its track on demand, and a dynamic serve
 * is deliberately one request per peer subscription. Resolving the track again to read the
 * fill's cache would mint a second producer nobody has accepted, so the fill has to read the
 * one already serving the subscription.
 */
test("draft-22: a fill works on a dynamically requested track", async () => {
	const fx = fixture();

	// Answer the request the subscription raises, the way an application serving on demand
	// does, rather than inserting the track up front.
	const serving = (async () => {
		const request = await wireOf(fx.broadcast).requested();
		if (!request) throw new Error("no track was requested");
		const track = request.accept({ timescale: Timescale.MILLI });
		const group = hooks.appendNext(track);
		for (let i = 0; i < 2; i++) {
			group.writeFrame({
				payload: new TextEncoder().encode(`0.${i}`),
				timestamp: Timestamp.fromMillis(Number(group.start) + i),
			});
		}
		return group;
	})();

	const { client, ok } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 7n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 0,
			filter: { kind: "nextObject" },
			fill: { filter: { kind: "relative", groups: 1n }, rangeFilters: false },
		}),
	);
	const group = await serving;

	try {
		expect(ok.largest).toEqual({ groupId: 0n, objectId: 1n });

		const fill = await nextUni(fx.uni);
		expect(await readFill(fill)).toEqual({
			requestId: 7n,
			objects: [
				{ group: 0, id: 0, payload: "0.0" },
				{ group: 0, id: 1, payload: "0.1" },
			],
			reset: undefined,
		});
	} finally {
		group.finish();
		fx.close();
		client.close();
	}
});

// A failed group stream must release that group while the subscription serves later ones.
test("a failed group open does not escape the subscription", async () => {
	using clock = manual();
	const fx = fixture();
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	const attempted = Promise.withResolvers<void>();
	const failure = new Error("stream opening failed");
	const opens = spyOn(Writer, "tryOpen").mockImplementationOnce(() => {
		attempted.resolve();
		return Promise.reject(failure);
	});
	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 7n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 0,
			filter: { kind: "absolute", startGroup: 0n, startObject: 0n },
		}),
	);

	try {
		writeGroup(track, 1);
		await attempted.promise;
		await clock.advance(Duration.ZERO);
		writeGroup(track, 1);

		const next = await fx.uni.read();
		if (next.done) throw new Error("subscription ended after its first group failed");
		const served = await readGroup(next.value);
		expect(served.sequence).toBe(1n);
		expect(served.objects).toEqual([{ id: 0, payload: "1.0" }]);
		expect(opens).toHaveBeenCalledTimes(2);
	} finally {
		opens.mockRestore();
		client.close();
		fx.close();
		await clock.advance(Duration.ZERO);
	}
});

// PUBLISH_DONE MUST wait until every stream the subscription will open is closed, so its
// Stream Count is final. A group still queued for a stream slot when the track ends is one.
test("draft-22: PUBLISH_DONE waits for a queued group and counts every stream", async () => {
	using clock = manual();
	const fx = fixture();
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));

	// Park the first stream open, the way a transport at its stream cap does.
	const slot = Promise.withResolvers<void>();
	const create = fx.pair.server.createUnidirectionalStream.bind(fx.pair.server);
	let parked = false;
	fx.pair.server.createUnidirectionalStream = async (options?: WebTransportSendStreamOptions) => {
		if (!parked) {
			parked = true;
			await slot.promise;
		}
		return create(options);
	};

	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 7n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 0,
			filter: { kind: "absolute", startGroup: 0n, startObject: 0n },
		}),
	);

	try {
		writeGroup(track, 1);
		track.finish();
		track.close();

		// Nothing ends the subscription while the group waits for its slot.
		const response = client.reader.u53();
		expect(await settlesWithin(response, clock, Duration.millis(20))).toBe(false);

		slot.resolve();
		const served = await nextUni(fx.uni);
		expect((await readGroup(served)).sequence).toBe(0n);

		expect(await response).toBe(PublishDone.id);
		const done = await PublishDone.decode(client.reader, V22);
		expect(done.statusCode).toBe(TRACK_ENDED_STATUS);
		// The group's stream and the END_OF_TRACK marker's.
		expect(done.streamCount).toBe(2n);

		const end = await nextUni(fx.uni);
		expect(await readEndOfTrack(end)).toBe(1n);
	} finally {
		fx.close();
		client.close();
	}
});

/**
 * A peer that did not send SOLICIT still gets NAMESPACE on its SUBSCRIBE_NAMESPACE
 * stream on draft-16 and later: one for a match that already exists, one announced
 * after, then NAMESPACE_DONE when that announcement ends.
 */
test.each([["draft-18", Version.DRAFT_18]] as const)(
	"a non-SOLICIT %s SUBSCRIBE_NAMESPACE carries NAMESPACE then NAMESPACE_DONE",
	async (_, version) => {
		const pair = createMockTransportPair(ALPN.DRAFT_18);
		const session = new NativeSession(pair.server, version, true);
		const { pub, origin } = publisher(pair.server, { requiresSolicitation: false, session });
		const early = publish(origin, Path.from("early-cam"));

		const subscription = await Stream.open(pair.client, { version });
		const accepted = await Stream.accept(pair.server, version);
		if (!accepted) throw new Error("missing subscription");
		const run = pub.runSubscribeNamespace(
			new SubscribeNamespace({ requestId: 1n, namespace: Path.empty() }),
			accepted,
		);

		try {
			expect(await subscription.reader.u53()).toBe(RequestOk.id);
			await RequestOk.decode(subscription.reader, version);

			expect(await subscription.reader.u53()).toBe(SubscribeNamespaceEntry.id);
			expect((await SubscribeNamespaceEntry.decode(subscription.reader, version)).suffix).toBe(
				Path.from("early-cam"),
			);

			publish(origin, Path.from("late-cam"));
			expect(await subscription.reader.u53()).toBe(SubscribeNamespaceEntry.id);
			expect((await SubscribeNamespaceEntry.decode(subscription.reader, version)).suffix).toBe(
				Path.from("late-cam"),
			);

			early.close();
			expect(await subscription.reader.u53()).toBe(SubscribeNamespaceEntryDone.id);
			expect((await SubscribeNamespaceEntryDone.decode(subscription.reader, version)).suffix).toBe(
				Path.from("early-cam"),
			);
		} finally {
			subscription.close();
			origin.close();
			await run;
		}
	},
);

for (const version of [Version.DRAFT_18] as const) {
	for (const declared of [false, true]) {
		for (const solicited of [false, true]) {
			for (const optIn of [false, true]) {
				test(`hidden negotiation: ${version}, declared=${declared}, solicited=${solicited}, optIn=${optIn}`, async () => {
					const pair = createMockTransportPair(ALPN.DRAFT_18);
					const origin = new OriginProducer();
					// Authorization heads must not replace the request's empty visibility prefix.
					const scope = Path.Prefixes.parse([".stats", "visible"]);
					const pub = new Publisher({
						quic: pair.server,
						session: new NativeSession(pair.server, version, true),
						publish: origin.scope(Path.empty(), scope).consume(),
						requiresSolicitation: solicited,
						hidden: declared,
					});
					publish(origin, Path.from(".stats/node"));
					publish(origin, Path.from("visible"));
					let subscription: Stream | undefined;
					let run: Promise<void>;
					if (solicited) {
						subscription = await Stream.open(pair.client, { version: version });
						const accepted = await Stream.accept(pair.server, version);
						if (!accepted) throw new Error("missing subscription");
						run = pub.runSubscribeNamespace(
							new SubscribeNamespace({ requestId: 0n, namespace: Path.empty(), hidden: optIn }),
							accepted,
						);
						expect(await subscription.reader.u53()).toBe(RequestOk.id);
						await RequestOk.decode(subscription.reader, version);
					} else {
						run = pub.runPublishNamespaces();
					}
					const expected = !declared || (solicited && optIn) ? [".stats/node", "visible"] : ["visible"];
					const advertisements: Stream[] = [];
					for (const path of expected) {
						if (subscription && true) {
							expect(await subscription.reader.u53()).toBe(SubscribeNamespaceEntry.id);
							expect((await SubscribeNamespaceEntry.decode(subscription.reader, version)).suffix).toBe(
								Path.from(path),
							);
						} else {
							const stream = await Stream.accept(pair.client, version);
							if (!stream) throw new Error("missing advertisement");
							advertisements.push(stream);
							expect(await stream.reader.u53()).toBe(PublishNamespace.id);
							const msg = await PublishNamespace.decode(stream.reader, version);
							expect(msg.trackNamespace).toBe(Path.from(path));
							await stream.writer.u53(RequestOk.id);
							await new RequestOk({}).encode(stream.writer, version);
						}
					}
					subscription?.close();
					origin.close();
					await run;
					for (const stream of advertisements) stream.close();
				});
			}
		}
	}
}

test("requester FIN keeps a draft-22 subscription serving; STOP_SENDING cancels it", async () => {
	const fx = fixture(Version.DRAFT_22);
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	const client = await Stream.open(fx.pair.client, { version: fx.version });
	const server = await Stream.accept(fx.pair.server, fx.version);
	if (!server) throw new Error("missing stream");
	const serving = fx.pub.runSubscribe(
		new Subscribe({
			requestId: 0n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 128,
		}),
		server,
	);
	try {
		expect(await client.reader.u53()).toBe(SubscribeOk.id);
		await SubscribeOk.decode(client.reader, fx.version);
		client.writer.close();
		await client.writer.closed;
		writeGroup(track, 1);
		const next = await fx.uni.read();
		expect(next.done).toBeFalse();
		if (next.done) throw new Error("subscription stopped after requester FIN");
		const reader = new Reader(next.value, undefined, fx.version);
		const header = await GroupMessage.decode(reader, fx.version);
		expect(header.groupId).toBe(0n);
		client.reader.stop(new Error("cancel"));
		await serving;
	} finally {
		client.close();
		track.finish();
		track.close();
		fx.close();
	}
});

for (const version of [Version.DRAFT_18] as const) {
	test(`requester FIN cancels a ${version.toString(16)} subscription`, async () => {
		const fx = fixture(version);
		const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
		const client = await Stream.open(fx.pair.client, { version: fx.version });
		const server = await Stream.accept(fx.pair.server, fx.version);
		if (!server) throw new Error("missing stream");
		const serving = fx.pub.runSubscribe(
			new Subscribe({
				requestId: 0n,
				trackNamespace: Path.from("test"),
				trackName: "video",
				subscriberPriority: 128,
			}),
			server,
		);
		try {
			expect(await client.reader.u53()).toBe(SubscribeOk.id);
			await SubscribeOk.decode(client.reader, fx.version);
			client.writer.close();
			await serving;
			expect(track.subscription.peek()).toBeUndefined();
		} finally {
			client.close();
			track.finish();
			track.close();
			fx.close();
		}
	});
}

test("REQUEST_UPDATE applies priority and preserves it when omitted", async () => {
	const fx = fixture(Version.DRAFT_18);
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 0n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 128,
		}),
	);
	try {
		const before = track.subscription.peek();
		await client.writer.write(new Uint8Array([0x02, 0, 4, 2, 1, 0x20, 10]));
		expect(await client.reader.u53()).toBe(RequestOk.id);
		await RequestOk.decode(client.reader, fx.version);
		expect(topPolicy(track.subscription.peek())?.priority).toBe(117);
		// Only the priority changes; the group range, and so its retention, survives.
		expect(track.subscription.peek()?.ranges).toEqual(
			before?.ranges?.map((range) => ({ ...range, priority: 117 })),
		);
		await client.writer.write(new Uint8Array([0x02, 0, 2, 4, 0]));
		expect(await client.reader.u53()).toBe(RequestOk.id);
		await RequestOk.decode(client.reader, fx.version);
		expect(topPolicy(track.subscription.peek())?.priority).toBe(117);
	} finally {
		client.close();
		track.finish();
		track.close();
		fx.close();
	}
});

test("REQUEST_UPDATE accepts delivery timeouts without changing the subscription", async () => {
	const fx = fixture(Version.DRAFT_18);
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 0n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 128,
		}),
	);
	try {
		const before = track.subscription.peek();
		await client.writer.write(new Uint8Array([0x02, 0, 6, 2, 2, 0x02, 7, 0x04, 9]));
		expect(await client.reader.u53()).toBe(RequestOk.id);
		await RequestOk.decode(client.reader, fx.version);
		expect(track.subscription.peek()).toEqual(before);
	} finally {
		client.close();
		track.finish();
		track.close();
		fx.close();
	}
});

test.each([
	["TRACK_PROPERTY_FILTER", Version.DRAFT_18, 0x29],
	["FILL_PARAMETERS with trailing bytes", Version.DRAFT_22, 0x23],
] as const)("%s on a subscription update closes with PROTOCOL_VIOLATION", async (_, version, key) => {
	const fx = fixture(version);
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	const client = await Stream.open(fx.pair.client, { version: fx.version });
	const server = await Stream.accept(fx.pair.server, fx.version);
	if (!server) throw new Error("missing subscribe stream");
	const serving = fx.pub
		.runSubscribe(
			new Subscribe({
				requestId: 0n,
				trackNamespace: Path.from("test"),
				trackName: "video",
				subscriberPriority: 128,
			}),
			server,
		)
		.then(
			() => undefined,
			(err: unknown) => err,
		);
	try {
		expect(await client.reader.u53()).toBe(SubscribeOk.id);
		await SubscribeOk.decode(client.reader, fx.version);
		await client.writer.write(new Uint8Array([0x02, 0, 6, 2, 1, key, 2, 0, 0]));
		const failure = await serving;
		expect(failure).toBeInstanceOf(ProtocolViolation);
		expect(Number((failure as ProtocolViolation).code)).toBe(0x03);
	} finally {
		client.close();
		track.finish();
		track.close();
		fx.close();
		await serving;
	}
});

test("unsupported REQUEST_UPDATE is refused and ends with UPDATE_FAILED", async () => {
	const fx = fixture(Version.DRAFT_18);
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 0n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 128,
		}),
	);
	try {
		// NEW_GROUP_REQUEST (0x32), on a track without DYNAMIC_GROUPS.
		await client.writer.write(new Uint8Array([0x02, 0, 4, 2, 1, 0x32, 0]));
		expect(await client.reader.u53()).toBe(RequestError.id);
		const refusal = await RequestError.decode(client.reader, fx.version);
		expect(refusal.errorCode).toBe(0x03);
		expect(await client.reader.u53()).toBe(PublishDone.id);
		const done = await PublishDone.decode(client.reader, fx.version);
		expect(done.statusCode).toBe(0x08);
	} finally {
		client.close();
		track.finish();
		track.close();
		fx.close();
	}
});

// FORWARD=0 drops the subscription, and its upstream demand, while the request stays; FORWARD=1
// subscribes again as a new SUBSCRIBE would, at the live edge.
test("a SUBSCRIBE pauses without demand and resumes as a new subscriber", async () => {
	for (const startPaused of [false, true]) {
		const fx = fixture(V22);
		const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
		const write = (text: string) => {
			const group = hooks.appendNext(track);
			group.writeFrame({
				payload: new TextEncoder().encode(text),
				timestamp: Timestamp.fromMillis(Number(group.start)),
			});
			group.finish();
		};
		const { client } = await runSubscribe(
			fx,
			new Subscribe({
				requestId: 0n,
				trackNamespace: Path.from("test"),
				trackName: "video",
				subscriberPriority: 128,
				filter: { kind: "nextObject" },
				forward: !startPaused,
			}),
		);
		const forward = async (requestId: bigint, on: boolean) => {
			const parameters = new Parameters();
			parameters.forward = on;
			await client.writer.u53(SubscribeUpdate.id);
			await new SubscribeUpdate({ requestId, parameters }).encode(client.writer, V22);
			expect(await client.reader.u53()).toBe(RequestOk.id);
			return RequestOk.decode(client.reader, V22);
		};
		try {
			write("before");
			if (!startPaused) {
				const before = await nextUni(fx.uni);
				expect((await readGroup(before)).objects).toEqual([{ id: 0, payload: "before" }]);
				await forward(2n, false);
			}
			while (track.subscription.peek() !== undefined) await track.subscription.changed();
			write("paused");

			const resumed = await forward(4n, true);
			expect(resumed.parameters.largest).toEqual({ groupId: 1n, objectId: 0n });
			write("after");
			for (;;) {
				const stream = await nextUni(fx.uni);
				const group = await readGroup(stream);
				const payloads = group.objects.map((object) => object.payload);
				expect(payloads).not.toContain("paused");
				expect(payloads).not.toContain("before");
				if (group.sequence === 2n) {
					expect(group.objects).toEqual([{ id: 0, payload: "after" }]);
					break;
				}
			}
		} finally {
			client.close();
			track.finish();
			track.close();
			fx.close();
		}
	}
});

// The source here is a datagram-only name: one with a stream track of the same name answers with
// that track alone, as its kinds are kept apart.
test("a paused relay subscription reacquires its upstream datagrams", async () => {
	// Held still, so a slow host never ages datagrams past MAX_AGE before they are sent.
	using _clock = manual();
	const source = new OriginProducer();
	const route = source.route(Path.from("test"));
	const datagrams = defined(route.broadcast.createDatagrams("audio", {}));
	const upstream = createMockTransportPair(ALPN.DRAFT_18);
	const url = new URL("https://localhost/resume");
	const peers = await Promise.all([
		connect({ url, transport: upstream.client }),
		accept({ url, transport: upstream.server, publish: source.consume() }),
	]);
	const original = wireOf(peers[0]).consume(Path.from("test"));
	const relay = new OriginProducer();
	const requests = relay.claim(Path.from("test"));
	const cursor = requests.requested();
	const routing = (async () => {
		for await (const request of cursor) request.serve(original);
	})();
	const fx = fixture(V22);
	fx.pub.close();
	fx.pub = new Publisher({
		quic: fx.pair.server,
		session: new NativeSession(fx.pair.server, V22, false),
		publish: relay.consume(),
		requiresSolicitation: false,
	});
	const received = fx.pair.client.datagrams.readable.getReader();
	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 0n,
			trackNamespace: Path.from("test"),
			trackName: "audio",
			subscriberPriority: 128,
		}),
	);
	const forward = async (id: bigint, on: boolean) => {
		const parameters = new Parameters();
		parameters.forward = on;
		await client.writer.u53(SubscribeUpdate.id);
		await new SubscribeUpdate({ requestId: id, parameters }).encode(client.writer, V22);
		expect(await client.reader.u53()).toBe(RequestOk.id);
		await RequestOk.decode(client.reader, V22);
	};
	try {
		datagrams.write({ timestamp: Timestamp.unscaled(0n), payload: Uint8Array.of(1) });
		expect((await received.read()).done).toBe(false);
		await forward(2n, false);
		while (datagrams.priority.peek() !== undefined) await datagrams.priority.changed();
		const before = upstream.client.sendStreams.bidi.length;
		await forward(4n, true);
		expect(upstream.client.sendStreams.bidi.length).toBe(before + 1);
		datagrams.write({ timestamp: Timestamp.unscaled(1n), payload: Uint8Array.of(2) });
		const next = await received.read();
		if (!next.value) throw new Error("no resumed relay datagram");
		expect((await ObjectDatagram.decode(next.value, V22)).body).toEqual({ payload: Uint8Array.of(2) });
	} finally {
		client.close();
		fx.pub.close();
		received.releaseLock();
		fx.close();
		requests.close();
		await routing;
		for (const peer of peers) peer.abort();
		original.close();
		relay.close();
		source.close();
	}
});

test.each(["writable", "createWritable"] as const)(
	"concurrent IETF subscriptions share the %s datagram transport",
	async (datagramWritable) => {
		using _clock = manual();
		const fx = fixture(V22, undefined, createMockTransportPair(ALPN.DRAFT_22, { datagramWritable }));
		const producers = ["audio", "video"].map((name) => defined(fx.broadcast.createDatagrams(name, {})));
		const received = fx.pair.client.datagrams.readable.getReader();
		const clients: Stream[] = [];
		try {
			for (const [i, name] of ["audio", "video"].entries()) {
				const { client } = await runSubscribe(
					fx,
					new Subscribe({
						requestId: BigInt(i * 2),
						trackNamespace: Path.from("test"),
						trackName: name,
						subscriberPriority: 128,
					}),
				);
				clients.push(client);
			}
			for (const [i, producer] of producers.entries()) {
				producer.write({ timestamp: Timestamp.unscaled(0n), payload: Uint8Array.of(i) });
				const next = await received.read();
				if (!next.value) throw new Error("missing concurrent datagram");
				const decoded = await ObjectDatagram.decode(next.value, V22);
				expect(decoded.trackAlias).toBe(BigInt(i * 2));
				expect(decoded.body).toEqual({ payload: Uint8Array.of(i) });
			}
		} finally {
			for (const client of clients) client.close();
			for (const producer of producers) producer.finish();
			received.releaseLock();
			fx.pub.close();
			fx.close();
		}
	},
);

test("a paused IETF subscription leaves a blocked datagram write", async () => {
	using _clock = manual();
	const pair = createMockTransportPair(ALPN.DRAFT_22);
	const started = Promise.withResolvers<void>();
	const release = Promise.withResolvers<void>();
	Object.defineProperty(pair.server.datagrams, "writable", {
		value: new WritableStream<Uint8Array>({
			write: async () => {
				started.resolve();
				await release.promise;
			},
		}),
	});
	const fx = fixture(V22, undefined, pair);
	const datagrams = defined(fx.broadcast.createDatagrams("audio", {}));
	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 0n,
			trackNamespace: Path.from("test"),
			trackName: "audio",
			subscriberPriority: 128,
		}),
	);
	try {
		datagrams.write({ timestamp: Timestamp.unscaled(0n), payload: Uint8Array.of(1) });
		await started.promise;
		const parameters = new Parameters();
		parameters.forward = false;
		await client.writer.u53(SubscribeUpdate.id);
		await new SubscribeUpdate({ requestId: 2n, parameters }).encode(client.writer, V22);
		expect(await client.reader.u53()).toBe(RequestOk.id);
		await RequestOk.decode(client.reader, V22);
		expect(datagrams.priority.peek()).toBeUndefined();
	} finally {
		release.resolve();
		client.close();
		datagrams.finish();
		fx.pub.close();
		fx.close();
	}
});

test.each([false, true])(
	"a name with both kinds answers a SUBSCRIBE with its stream track alone (front %p)",
	async (routed) => {
		const fx = fixture(V22, undefined, undefined, routed);
		const datagrams = defined(fx.broadcast.createDatagrams("audio", { timescale: Timescale.MILLI }));
		const track = defined(fx.broadcast.createTrack("audio", { timescale: Timescale.MILLI }));
		const received = fx.pair.client.datagrams.readable.getReader();
		const { client } = await runSubscribe(
			fx,
			new Subscribe({
				requestId: 0n,
				trackNamespace: Path.from("test"),
				trackName: "audio",
				subscriberPriority: 128,
			}),
		);
		try {
			datagrams.write({ timestamp: Timestamp.fromMillis(0), payload: Uint8Array.of(9) });
			writeGroup(track, 1);
			const group = await readGroup(await nextUni(fx.uni));
			expect(group.objects).toHaveLength(1);
			// The stream track answered, so the datagram track's write went nowhere.
			datagrams.write({ timestamp: Timestamp.fromMillis(1), payload: Uint8Array.of(10) });
			expect(datagrams.priority.peek()).toBeUndefined();
		} finally {
			received.releaseLock();
			client.close();
			track.close();
			datagrams.finish();
			fx.close();
		}
	},
);

test("a resume looks its datagram track up again once its stream track aborted", async () => {
	using _clock = manual();
	const fx = fixture(V22);
	const track = defined(fx.broadcast.createTrack("audio", { timescale: Timescale.MILLI }));
	const datagrams = defined(fx.broadcast.createDatagrams("audio", { timescale: Timescale.MILLI }));
	const received = fx.pair.client.datagrams.readable.getReader();
	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 0n,
			trackNamespace: Path.from("test"),
			trackName: "audio",
			subscriberPriority: 128,
		}),
	);
	const forward = async (id: bigint, on: boolean) => {
		const parameters = new Parameters();
		parameters.forward = on;
		await client.writer.u53(SubscribeUpdate.id);
		await new SubscribeUpdate({ requestId: id, parameters }).encode(client.writer, V22);
		expect(await client.reader.u53()).toBe(RequestOk.id);
		await RequestOk.decode(client.reader, V22);
	};
	try {
		await forward(2n, false);
		hooks.abortTrack(track, new Error("gone"));
		// Only an abort evicts a track; its release settles asynchronously.
		await Promise.resolve();
		await forward(4n, true);
		datagrams.write({ timestamp: Timestamp.fromMillis(1), payload: Uint8Array.of(7) });
		const next = await received.read();
		if (!next.value) throw new Error("no resumed datagram");
		expect((await ObjectDatagram.decode(next.value, V22)).body).toEqual({ payload: Uint8Array.of(7) });
	} finally {
		received.releaseLock();
		client.close();
		datagrams.finish();
		fx.close();
	}
});

test("a datagram-only SUBSCRIBE releases demand on pause and resumes", async () => {
	using _clock = manual();
	for (const startPaused of [false, true]) {
		const fx = fixture(V22);
		const datagrams = defined(fx.broadcast.createDatagrams("audio", {}));
		const received = fx.pair.client.datagrams.readable.getReader();
		const { client } = await runSubscribe(
			fx,
			new Subscribe({
				requestId: 0n,
				trackNamespace: Path.from("test"),
				trackName: "audio",
				subscriberPriority: 128,
				forward: !startPaused,
			}),
		);
		const forward = async (id: bigint, on: boolean) => {
			const parameters = new Parameters();
			parameters.forward = on;
			await client.writer.u53(SubscribeUpdate.id);
			await new SubscribeUpdate({ requestId: id, parameters }).encode(client.writer, V22);
			expect(await client.reader.u53()).toBe(RequestOk.id);
			await RequestOk.decode(client.reader, V22);
		};
		try {
			if (!startPaused) {
				datagrams.write({ timestamp: Timestamp.unscaled(0n), payload: Uint8Array.of(1) });
				expect((await received.read()).done).toBe(false);
				await forward(2n, false);
			}
			while (datagrams.priority.peek() !== undefined) await datagrams.priority.changed();
			datagrams.write({ timestamp: Timestamp.unscaled(1n), payload: Uint8Array.of(2) });
			await forward(4n, true);
			datagrams.write({ timestamp: Timestamp.unscaled(2n), payload: Uint8Array.of(3) });
			const next = await received.read();
			if (!next.value) throw new Error("no resumed datagram");
			const decoded = await ObjectDatagram.decode(next.value, V22);
			expect(decoded.body).toEqual({ payload: Uint8Array.of(3) });
			datagrams.finish();
			expect(await client.reader.u53()).toBe(PublishDone.id);
			expect((await PublishDone.decode(client.reader, V22)).streamCount).toBe(0n);
		} finally {
			received.releaseLock();
			client.close();
			datagrams.finish();
			fx.close();
		}
	}
});

test("a paused SUBSCRIBE ends once its grant is revoked", async () => {
	const grant = new Signal<Grant | undefined>(undefined);
	const fx = fixture(V22, grant);
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 0n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 128,
			filter: { kind: "nextObject" },
			forward: false,
		}),
	);
	try {
		grant.set({ publish: new Path.Prefixes(), subscribe: new Path.Prefixes() });
		expect(await client.reader.u53()).toBe(PublishDone.id);
		expect((await PublishDone.decode(client.reader, V22)).statusCode).toBe(PublishDoneStatus.UNAUTHORIZED);
	} finally {
		client.close();
		track.finish();
		track.close();
		fx.close();
	}
});

// The track has no max age, so only the pause itself can release a write parked on flow control.
// A group stream whose writes never complete, recording the reason it was reset with.
function stalledStream() {
	let writing!: () => void;
	const parked = new Promise<void>((resolve) => {
		writing = resolve;
	});
	const state: { reset?: unknown } = {};
	let abort!: (reason: unknown) => void;
	const aborted = new Promise<unknown>((resolve) => {
		abort = resolve;
	});
	const stream = new WritableStream<Uint8Array>({
		start(controller) {
			controller.signal.addEventListener("abort", () => {
				state.reset = controller.signal.reason;
				abort(controller.signal.reason);
			});
		},
		write() {
			writing();
			return new Promise<void>(() => {});
		},
	});
	return { stream, parked, state, aborted };
}

// CANCELLED, as the draft asks of a reset the subscriber caused, whichever write it interrupts.
test("a pause resets a group stream parked on flow control", async () => {
	const fx = fixture(V22);
	const { stream: stalled, parked, state } = stalledStream();
	spyOn(fx.pair.server, "createUnidirectionalStream").mockImplementationOnce(async () => stalled);
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 0n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 128,
			filter: { kind: "nextObject" },
		}),
	);
	try {
		hooks.appendNext(track).writeFrame({ payload: new TextEncoder().encode("parked"), timestamp: Timestamp.now() });
		await parked;
		const parameters = new Parameters();
		parameters.forward = false;
		await client.writer.u53(SubscribeUpdate.id);
		await new SubscribeUpdate({ requestId: 2n, parameters }).encode(client.writer, V22);
		expect(await client.reader.u53()).toBe(RequestOk.id);
		expect(state.reset).toBeDefined();
		expect(fromTransport(state.reset, { version: V22 })).toMatchObject({ code: StreamCode.Cancel });
	} finally {
		client.close();
		track.finish();
		track.close();
		fx.close();
	}
});

// A range update that excludes a group mid-write resets its stream with CANCELLED too.
test("draft-22: narrowing resets a group stream parked on flow control", async () => {
	const fx = fixture(V22);
	const { stream: stalled, parked, aborted } = stalledStream();
	spyOn(fx.pair.server, "createUnidirectionalStream").mockImplementationOnce(async () => stalled);
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 0n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 128,
			filter: { kind: "nextObject" },
		}),
	);
	const open = hooks.appendNext(track);
	try {
		open.writeFrame({ payload: new TextEncoder().encode("parked"), timestamp: Timestamp.now() });
		await parked;
		const parameters = new Parameters();
		parameters.subscriptionFilter = { kind: "absolute", startGroup: 1n, startObject: 0n };
		await client.writer.u53(SubscribeUpdate.id);
		await new SubscribeUpdate({ requestId: 2n, parameters }).encode(client.writer, V22);
		expect(await client.reader.u53()).toBe(RequestOk.id);
		const reason = await aborted;
		expect(fromTransport(reason, { version: V22 })).toMatchObject({ code: StreamCode.Cancel });
	} finally {
		open.finish();
		client.close();
		track.finish();
		track.close();
		fx.close();
	}
});

test("namespace subscription survives requester FIN and stops on STOP_SENDING", async () => {
	const version = Version.DRAFT_22;
	const pair = createMockTransportPair(ALPN.DRAFT_22);
	const { pub, origin } = publisher(pair.server, {
		session: new NativeSession(pair.server, version, false),
		requiresSolicitation: true,
	});
	const client = await Stream.open(pair.client, { version: version });
	const server = await Stream.accept(pair.server, version);
	if (!server) throw new Error("missing namespace request stream");
	const running = pub.runSubscribeNamespace(
		new SubscribeNamespace({ requestId: 0n, namespace: Path.from("") }),
		server,
	);
	try {
		expect(await client.reader.u53()).toBe(RequestOk.id);
		await RequestOk.decode(client.reader, version);
		client.writer.close();
		await client.writer.closed;
		const broadcast = publish(origin, Path.from("after-fin"));
		expect(await client.reader.u53()).toBe(SubscribeNamespaceEntry.id);
		expect((await SubscribeNamespaceEntry.decode(client.reader, version)).suffix).toBe(Path.from("after-fin"));
		client.reader.stop(new Error("cancel"));
		await running;
		broadcast.close();
	} finally {
		client.close();
		origin.close();
	}
});

test("namespace updates move the prefix after acknowledgement", async () => {
	for (const version of [Version.DRAFT_18, Version.DRAFT_20, Version.DRAFT_22, Version.DRAFT_23]) {
		const pair = createMockTransportPair(ALPNS[version]);
		const { pub, origin } = publisher(pair.server, {
			session: new NativeSession(pair.server, version, false),
			requiresSolicitation: true,
		});
		const old = publish(origin, Path.from("old/first"));
		const fresh = publish(origin, Path.from("new/second"));
		const client = await Stream.open(pair.client, { version });
		const server = await Stream.accept(pair.server, version);
		if (!server) throw new Error("missing namespace stream");
		const running = pub.runSubscribeNamespace(
			new SubscribeNamespace({ requestId: 0n, namespace: Path.from("old") }),
			server,
		);
		try {
			expect(await client.reader.u53()).toBe(RequestOk.id);
			await RequestOk.decode(client.reader, version);
			expect(await client.reader.u53()).toBe(SubscribeNamespaceEntry.id);
			expect((await SubscribeNamespaceEntry.decode(client.reader, version)).suffix).toBe(Path.from("first"));
			const update = [0x02, ...framed([2, 1, 0x34, 1, 3, 110, 101, 119], version)];
			await client.writer.write(Uint8Array.from(update.slice(0, -5)));
			// Finishing the same frame must apply it exactly once.
			await client.writer.write(Uint8Array.from(update.slice(-5)));
			expect(await client.reader.u53()).toBe(SubscribeNamespaceEntryDone.id);
			expect((await SubscribeNamespaceEntryDone.decode(client.reader, version)).suffix).toBe(Path.from("first"));
			expect(await client.reader.u53()).toBe(RequestOk.id);
			await RequestOk.decode(client.reader, version);
			expect(await client.reader.u53()).toBe(SubscribeNamespaceEntry.id);
			expect((await SubscribeNamespaceEntry.decode(client.reader, version)).suffix).toBe(Path.from("second"));
			if (version >= Version.DRAFT_20) {
				await client.writer.write(Uint8Array.from([0x02, ...framed([4, 1, 0x34, 1, 1, 46], version)]));
				expect(await client.reader.u53()).toBe(RequestError.id);
				expect((await RequestError.decode(client.reader, version)).errorCode).toBe(0x10);
				await running;
			}
		} finally {
			client.close();
			origin.close();
			old.close();
			fresh.close();
			await running;
		}
	}
});

/** MoQ Active Count: the REQUEST_OK counts the NAMESPACEs sent ahead of any change. */
test("a counted answer names the NAMESPACEs that follow it", async () => {
	for (const activeCount of [true, false]) {
		const pair = createMockTransportPair(ALPN.DRAFT_18);
		const { pub, origin } = publisher(pair.server, { requiresSolicitation: true, activeCount });
		publish(origin, Path.from("a"));
		publish(origin, Path.from("b"));

		const subscription = await Stream.open(pair.client, { version: VERSION });
		const accepted = await Stream.accept(pair.server, VERSION);
		if (!accepted) throw new Error("the subscription stream was never accepted");
		void pub.runSubscribeNamespace(new SubscribeNamespace({ requestId: 0n, namespace: Path.empty() }), accepted);

		expect(await subscription.reader.u53()).toBe(RequestOk.id);
		const ok = await RequestOk.decode(subscription.reader, VERSION);
		expect(ok.parameters.activeCount).toBe(activeCount ? 2 : undefined);
		const suffixes = [];
		for (let i = 0; i < 2; i++) {
			expect(await subscription.reader.u53()).toBe(SubscribeNamespaceEntry.id);
			suffixes.push((await SubscribeNamespaceEntry.decode(subscription.reader, VERSION)).suffix);
		}
		expect(suffixes.sort()).toEqual([Path.from("a"), Path.from("b")]);

		subscription.close();
		origin.close();
	}
});

test("draft-22: a range update replaces the live subscription bounds", async () => {
	const fx = fixture();
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 0n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 0,
		}),
	);
	try {
		const parameters = new Parameters();
		parameters.subscriptionFilter = {
			kind: "absolute",
			startGroup: 2n,
			startObject: 1n,
			endGroup: 3n,
			endObject: 0n,
		};
		await client.writer.u53(SubscribeUpdate.id);
		await new SubscribeUpdate({ requestId: 2n, parameters }).encode(client.writer, fx.version);
		expect(await client.reader.u53()).toBe(RequestOk.id);
		await RequestOk.decode(client.reader, fx.version);
		for (let i = 0; i < 5; i++) writeGroup(track, 2);
		track.finish();
		track.close();
		const served: ServedGroup[] = [];
		for (let i = 0; i < 2; i++) {
			const stream = await nextUni(fx.uni);
			served.push(await readGroup(stream));
		}
		expect(
			served
				.sort((a, b) => Number(a.sequence - b.sequence))
				.map(({ sequence: key, objects }) => ({ key: key, objects })),
		).toEqual([
			{ key: 2n, objects: [{ id: 1, payload: "2.1" }] },
			{ key: 3n, objects: [{ id: 0, payload: "3.0" }] },
		]);
		expect(await client.reader.u53()).toBe(PublishDone.id);
		const done = await PublishDone.decode(client.reader, fx.version);
		expect(done.statusCode).toBe(TRACK_ENDED_STATUS);
		// The range ends at group 3, short of the track's end, so no END_OF_TRACK.
		expect(done.streamCount).toBe(2n);
	} finally {
		client.close();
		track.finish();
		track.close();
		fx.close();
	}
});

test("IETF draft-18: range updates preserve the shared subscription", async () => {
	const fx = fixture(Version.DRAFT_18);
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 0n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 0,
		}),
	);
	try {
		for (const id of [2n, 4n]) {
			const parameters = new Parameters();
			if (id === 2n)
				parameters.subscriptionFilter = { kind: "absolute", startGroup: 6n, startObject: 0n, endGroup: 7n };
			await client.writer.u53(SubscribeUpdate.id);
			await new SubscribeUpdate({ requestId: id, parameters }).encode(client.writer, fx.version);
			expect(await client.reader.u53()).toBe(RequestOk.id);
			await RequestOk.decode(client.reader, fx.version);
			expect(track.subscription.peek()?.ranges).toEqual([{ start: 6n, end: 7n }]);
		}
	} finally {
		client.close();
		track.finish();
		track.close();
		fx.close();
	}
});

test("draft-22: an update fills its snapshot under its own request ID", async () => {
	const fx = fixture();
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	for (let i = 0; i < 3; i++) writeGroup(track, 2);
	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 0n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 0,
			filter: { kind: "absolute", startGroup: 3n, startObject: 0n },
		}),
	);
	try {
		const parameters = new Parameters();
		parameters.subscriptionFilter = { kind: "nextObject" };
		parameters.fillParameters = Filter.encodeFill(
			{ filter: { kind: "relative", groups: 1n }, groupOrder: "ascending", rangeFilters: false },
			fx.version,
		);
		await client.writer.u53(SubscribeUpdate.id);
		await new SubscribeUpdate({ requestId: 2n, parameters }).encode(client.writer, fx.version);
		expect(await client.reader.u53()).toBe(RequestOk.id);
		const ok = await RequestOk.decode(client.reader, fx.version);
		expect(ok.parameters.largest).toEqual({ groupId: 2n, objectId: 1n });
		// The live tail is an independent stream, so find the fill by its header.
		let served: ServedFill | undefined;
		for (let i = 0; i < 2; i++) {
			const stream = await nextUni(fx.uni);
			const reader = new Reader(stream, undefined, V22);
			if ((await reader.peekU62()) === BigInt(FetchHeader.type)) served = await readFill(reader, "ascending");
			else expect((await readGroup(reader)).objects).toEqual([]);
		}
		if (!served) throw new Error("missing update fill");
		expect(served.requestId).toBe(2n);
		expect(served.reset).toBeUndefined();
		expect(served.objects).toEqual(
			[2].flatMap((group) => [0, 1].map((id) => ({ group, id, payload: `${group}.${id}` }))),
		);
	} finally {
		client.close();
		track.finish();
		track.close();
		fx.close();
	}
});

test("draft-22: an empty newer group is not an object in Largest or a relative fill", async () => {
	const fx = fixture();
	// No max age, so the superseded group stays fresh enough to fill.
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	writeGroup(track, 2);
	const empty = hooks.appendNext(track);
	const { client, ok } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 0n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 0,
			filter: { kind: "absolute", startGroup: 2n, startObject: 0n },
			fill: { filter: { kind: "relative", groups: 1n }, rangeFilters: false },
		}),
	);
	try {
		expect(ok.largest).toEqual({ groupId: 0n, objectId: 1n });
		expect(track.largest()).toEqual({ group: 1n, frame: 0 });
		const stream = await nextUni(fx.uni);
		const served = await readFill(stream);
		expect(served.reset).toBeUndefined();
		expect(served.objects).toEqual([0, 1].map((id) => ({ group: 0, id, payload: `0.${id}` })));
	} finally {
		client.close();
		empty.finish();
		track.finish();
		track.close();
		fx.close();
	}
});

test("draft-22: reported Largest survives absent headers, older cache entries, and eviction", async () => {
	using clock = manual();
	const fx = fixture();
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	hooks.reportedLargest(track, { group: 4n, frame: 3 }, false);
	const { client, ok } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 0n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 0,
			filter: { kind: "absolute", startGroup: 6n, startObject: 0n },
		}),
	);
	try {
		expect(ok.largest).toEqual({ groupId: 4n, objectId: 3n });
		writeGroup(track, 2);
		const empty = hooks.appendNext(track);
		await clock.advance(Duration.millis(60_000));
		expect(hooks.cachedLargest(track)).toBeUndefined();
		const parameters = new Parameters();
		parameters.subscriptionFilter = { kind: "absolute", startGroup: 6n, startObject: 0n };
		await client.writer.u53(SubscribeUpdate.id);
		await new SubscribeUpdate({ requestId: 2n, parameters }).encode(client.writer, fx.version);
		expect(await client.reader.u53()).toBe(RequestOk.id);
		expect((await RequestOk.decode(client.reader, fx.version)).parameters.largest).toEqual({
			groupId: 4n,
			objectId: 3n,
		});
		empty.finish();
	} finally {
		client.close();
		track.finish();
		track.close();
		fx.close();
	}
});

test.each(["reported group", "empty group"] as const)(
	"draft-22: Next Object on a %s delivers its first object",
	async (kind) => {
		const fx = fixture();
		const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
		// What an IETF SUBSCRIBE_OK leaves on a cold copy: the group, but no frame it can name.
		if (kind === "reported group") hooks.reportedGroup(track, 0n);
		const empty = kind === "empty group" ? hooks.appendNext(track) : undefined;
		const { client, ok } = await runSubscribe(
			fx,
			new Subscribe({
				requestId: 0n,
				trackNamespace: Path.from("test"),
				trackName: "video",
				subscriberPriority: 0,
				filter: { kind: "nextObject" },
				fill: { filter: { kind: "relative", groups: 1n }, rangeFilters: false },
			}),
		);
		const group = empty ?? hooks.appendNext(track);
		try {
			expect(ok.largest).toBeUndefined();
			expect(group.start).toBe(0n);
			group.writeFrame({
				payload: new TextEncoder().encode("first"),
				timestamp: Timestamp.fromMillis(Number(group.start)),
			});
			group.finish();
			const stream = await nextUni(fx.uni);
			expect((await readGroup(stream)).objects).toEqual([{ id: 0, payload: "first" }]);
		} finally {
			client.close();
			group.finish();
			track.finish();
			track.close();
			fx.close();
		}
	},
);

test("draft-22: cancellation releases a fill parked on flow control", async () => {
	const fx = fixture();
	const parked = Promise.withResolvers<void>();
	let reset = false;
	const stalled = new WritableStream<Uint8Array>({
		start(controller) {
			controller.signal.addEventListener("abort", () => {
				reset = true;
			});
		},
		write() {
			parked.resolve();
			return new Promise<void>(() => {});
		},
	});
	spyOn(fx.pair.server, "createUnidirectionalStream").mockImplementationOnce(async () => stalled);
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	writeGroup(track, 1);
	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 0n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 0,
			filter: { kind: "absolute", startGroup: 10n, startObject: 0n },
			fill: { filter: { kind: "unfiltered" }, rangeFilters: false },
		}),
	);
	try {
		await parked.promise;
		client.close();
		while (track.subscription.peek() !== undefined) await track.subscription.changed();
		expect(reset).toBe(true);
	} finally {
		client.close();
		track.finish();
		track.close();
		fx.close();
	}
});

// A fill whose FIN waits on an acknowledgement still holds the connection, so the subscriber
// leaving resets it, as it does a fill still writing, rather than leave it to the session.
test("draft-22: cancellation resets a fill whose FIN is unacknowledged", async () => {
	const fx = fixture();
	const finished = Promise.withResolvers<void>();
	let reset = false;
	const unacknowledged = new WritableStream<Uint8Array>({
		start(controller) {
			controller.signal.addEventListener("abort", () => {
				reset = true;
			});
		},
		close() {
			finished.resolve();
			return new Promise<void>(() => {});
		},
	});
	spyOn(fx.pair.server, "createUnidirectionalStream").mockImplementationOnce(async () => unacknowledged);
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	writeGroup(track, 1);
	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 0n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 0,
			filter: { kind: "absolute", startGroup: 10n, startObject: 0n },
			fill: { filter: { kind: "unfiltered" }, rangeFilters: false },
		}),
	);
	try {
		await finished.promise;
		expect(reset).toBe(false);
		client.close();
		while (track.subscription.peek() !== undefined) await track.subscription.changed();
		expect(reset).toBe(true);
	} finally {
		client.close();
		track.finish();
		track.close();
		fx.close();
	}
});

// A fill whose FIN waits on an acknowledgement resets once its group goes stale under the
// subscription's budget, as the Rust fill does, rather than hold the connection for stale bytes.
// Routed through an identity, the fill reads a resume reader whose own timeline stays empty, so
// the group is judged by the copy that holds it.
// With every byte acknowledged, only the FIN remains, so it keeps waiting for clean EOF.
test.each([
	["plain", false],
	["routed", false],
	["plain", true],
	["routed", true],
])(
	"draft-22: a %s fill whose FIN is unacknowledged resets at expiry only with bytes unacknowledged (bytes acked=%p)",
	async (route, acked) => {
		const fx = fixture(V22, undefined, undefined, route === "routed");
		acknowledging(fx.pair.server);
		const finished = Promise.withResolvers<void>();
		let reset = false;
		const resets = Promise.withResolvers<void>();
		const unacknowledged = new WritableStream<Uint8Array>({
			start(controller) {
				controller.signal.addEventListener("abort", () => {
					reset = true;
					resets.resolve();
				});
			},
			close() {
				finished.resolve();
				return new Promise<void>(() => {});
			},
		});
		const asked = Promise.withResolvers<void>();
		spyOn(fx.pair.server, "createUnidirectionalStream").mockImplementationOnce(async () =>
			withAcks(unacknowledged, acked, asked),
		);
		const track = defined(
			fx.broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: Duration.millis(500) }),
		);
		writeGroup(track, 1);
		const { client } = await runSubscribe(
			fx,
			new Subscribe({
				requestId: 0n,
				trackNamespace: Path.from("test"),
				trackName: "video",
				subscriberPriority: 0,
				filter: { kind: "absolute", startGroup: 10n, startObject: 0n },
				fill: { filter: { kind: "unfiltered" }, rangeFilters: false },
			}),
		);
		try {
			await finished.promise;
			expect(reset).toBe(false);
			// The track runs a second past the filled group's successor.
			for (const ms of [1000, 2000]) {
				const group = hooks.appendNext(track);
				group.writeFrame({ payload: new TextEncoder().encode("edge"), timestamp: Timestamp.fromMillis(ms) });
				group.finish();
			}
			if (acked) {
				await Promise.race([asked.promise, resets.promise]);
				await yieldNow();
				expect(reset).toBe(false);
			} else {
				await resets.promise;
			}
		} finally {
			client.close();
			track.finish();
			track.close();
			fx.close();
		}
	},
);

// A fill reads the cache through forks of its own, ranked at the converted subscriber
// priority. Copied unconverted, wire 100 would raise the track's aggregate from 27 to 100,
// and wire 191 is outside the model's -128..=127, so the fork throws and the fill never runs.
test("draft-22: a SUBSCRIBE's fill reads the cache at the converted subscriber priority", async () => {
	const fx = fixture();
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	writeGroup(track, 2);
	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 0n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 191,
			filter: { kind: "absolute", startGroup: 10n, startObject: 0n },
			fill: { filter: { kind: "unfiltered" }, rangeFilters: false },
		}),
	);
	try {
		expect(topPolicy(track.subscription.peek())?.priority).toBe(-64);
		const stream = await nextUni(fx.uni);
		const served = await readFill(new Reader(stream, undefined, V22), "ascending");
		expect(served.reset).toBeUndefined();
		expect(served.objects).toEqual([0, 1].map((id) => ({ group: 0, id, payload: `0.${id}` })));
	} finally {
		client.close();
		track.finish();
		track.close();
		fx.close();
	}
});

test("draft-22: narrowing gives up an excluded group's open stream", async () => {
	const fx = fixture();
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	const open = hooks.appendNext(track);
	open.writeFrame({ payload: new Uint8Array([1]), timestamp: Timestamp.fromMillis(Number(open.start)) });
	const { client } = await runSubscribe(
		fx,
		new Subscribe({ requestId: 0n, trackNamespace: Path.from("test"), trackName: "video", subscriberPriority: 0 }),
	);
	try {
		const stream = await nextUni(fx.uni);
		const [data, observed] = stream.tee();
		const reading = readGroup(data).then(() => undefined, error);
		const reader = new Reader(observed, undefined, V22);
		const header = await GroupMessage.decode(reader, V22);
		expect((await reader.decode((body) => Frame.decode(body, header.flags))).payload).toEqual(new Uint8Array([1]));
		reader.stop(new Error("observation complete"));
		const parameters = new Parameters();
		parameters.subscriptionFilter = { kind: "absolute", startGroup: 1n, startObject: 0n };
		await client.writer.u53(SubscribeUpdate.id);
		await new SubscribeUpdate({ requestId: 2n, parameters }).encode(client.writer, fx.version);
		expect(await client.reader.u53()).toBe(RequestOk.id);
		await RequestOk.decode(client.reader, fx.version);
		expect(await reading).toMatchObject({ code: StreamCode.Cancel });
		// The publisher remains usable; only this subscription stopped its old group.
		open.writeFrame({ payload: new Uint8Array([2]), timestamp: Timestamp.fromMillis(Number(open.start)) });
		writeGroup(track, 1);
		const next = await nextUni(fx.uni);
		expect((await readGroup(next)).sequence).toBe(1n);
	} finally {
		open.finish();
		client.close();
		track.finish();
		track.close();
		fx.close();
	}
});

test("draft-22: an update reopening a drained subscription serves its tail", async () => {
	const fx = fixture();
	// The SUBSCRIBE's fill waits for stream credit, holding the request open past the track's end.
	const credit = Promise.withResolvers<void>();
	const createUni = fx.pair.server.createUnidirectionalStream.bind(fx.pair.server);
	spyOn(fx.pair.server, "createUnidirectionalStream").mockImplementationOnce(async (options) => {
		await credit.promise;
		return createUni(options);
	});
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	const open = hooks.appendNext(track);
	open.writeFrame({ payload: new TextEncoder().encode("head"), timestamp: Timestamp.now() });
	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 0n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 0,
			filter: { kind: "absolute", startGroup: 5n, startObject: 0n },
			fill: { filter: { kind: "absolute", startGroup: 0n, startObject: 0n }, rangeFilters: false },
		}),
	);
	try {
		// The open group stays open: the end falls after it.
		track.finish();
		const parameters = new Parameters();
		parameters.subscriptionFilter = { kind: "absolute", startGroup: 0n, startObject: 0n };
		parameters.fillParameters = Filter.encodeFill({ rangeFilters: false }, fx.version);
		await client.writer.u53(SubscribeUpdate.id);
		await new SubscribeUpdate({ requestId: 2n, parameters }).encode(client.writer, fx.version);
		credit.resolve();
		expect(await client.reader.u53()).toBe(RequestOk.id);
		await RequestOk.decode(client.reader, fx.version);
		open.writeFrame({ payload: new TextEncoder().encode("tail"), timestamp: Timestamp.now() });
		open.finish();
		expect(await client.reader.u53()).toBe(PublishDone.id);
		const done = await PublishDone.decode(client.reader, fx.version);
		// Both fills, the tail's group, then END_OF_TRACK once they closed.
		expect(done.streamCount).toBe(4n);
		expect((await readServed(fx.uni, 3)).sort()).toEqual(["head", "head", "tail"]);
		expect(await readEndOfTrack(await nextUni(fx.uni))).toBe(1n);
	} finally {
		open.finish();
		client.close();
		track.close();
		fx.close();
	}
});

test("draft-22: widening with a fill keeps the open live group", async () => {
	using clock = manual();
	const fx = fixture();
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	writeGroup(track, 1);
	const open = hooks.appendNext(track);
	open.writeFrame({ payload: new TextEncoder().encode("1.0"), timestamp: Timestamp.fromMillis(Number(open.start)) });
	const { client } = await runSubscribe(
		fx,
		new Subscribe({ requestId: 0n, trackNamespace: Path.from("test"), trackName: "video", subscriberPriority: 0 }),
	);
	try {
		const live = await nextUni(fx.uni);
		const reading = readGroup(live);
		const parameters = new Parameters();
		parameters.subscriptionFilter = { kind: "absolute", startGroup: 1n, startObject: 0n };
		parameters.fillParameters = Filter.encodeFill(
			{ filter: { kind: "relative", groups: 1n }, groupOrder: "ascending", rangeFilters: false },
			fx.version,
		);
		await client.writer.u53(SubscribeUpdate.id);
		await new SubscribeUpdate({ requestId: 2n, parameters }).encode(client.writer, fx.version);
		expect(await client.reader.u53()).toBe(RequestOk.id);
		await RequestOk.decode(client.reader, fx.version);
		const fill = await nextUni(fx.uni);
		expect((await readFill(fill, "ascending")).objects).toEqual([{ group: 1, id: 0, payload: "1.0" }]);
		open.writeFrame({
			payload: new TextEncoder().encode("1.1"),
			timestamp: Timestamp.fromMillis(Number(open.start)),
		});
		open.finish();
		// The live stream still owns the rest of its group, so nothing else repeats it.
		expect((await reading).objects).toEqual([
			{ id: 0, payload: "1.0" },
			{ id: 1, payload: "1.1" },
		]);
		expect(await opens(fx.uni.read(), clock)).toBe(false);
	} finally {
		open.finish();
		client.close();
		track.finish();
		track.close();
		fx.close();
	}
});

test("draft-22: a fill-only update short of the edge keeps the live join's floor", async () => {
	using clock = manual();
	const fx = fixture();
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	writeGroup(track, 1);
	const open = hooks.appendNext(track);
	open.writeFrame({ payload: new TextEncoder().encode("1.0"), timestamp: Timestamp.fromMillis(Number(open.start)) });
	const { client } = await runSubscribe(
		fx,
		new Subscribe({ requestId: 0n, trackNamespace: Path.from("test"), trackName: "video", subscriberPriority: 0 }),
	);
	try {
		const live = await nextUni(fx.uni);
		const reading = readGroup(live);
		const parameters = new Parameters();
		parameters.fillParameters = Filter.encodeFill(
			{
				filter: { kind: "absolute", startGroup: 0n, startObject: 0n, endGroup: 0n },
				groupOrder: "ascending",
				rangeFilters: false,
			},
			fx.version,
		);
		await client.writer.u53(SubscribeUpdate.id);
		await new SubscribeUpdate({ requestId: 2n, parameters }).encode(client.writer, fx.version);
		expect(await client.reader.u53()).toBe(RequestOk.id);
		await RequestOk.decode(client.reader, fx.version);
		const fill = await nextUni(fx.uni);
		expect((await readFill(fill, "ascending")).reset).toBeDefined();
		open.writeFrame({
			payload: new TextEncoder().encode("1.1"),
			timestamp: Timestamp.fromMillis(Number(open.start)),
		});
		open.finish();
		expect((await reading).objects).toEqual([
			{ id: 0, payload: "1.0" },
			{ id: 1, payload: "1.1" },
		]);
		// The refused fill never changes the live cursor.
		expect(await opens(fx.uni.read(), clock)).toBe(false);
	} finally {
		open.finish();
		client.close();
		track.finish();
		track.close();
		fx.close();
	}
});

test("draft-22: a fill-only update keeps the subscription's floor", async () => {
	using clock = manual();
	const fx = fixture();
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	writeGroup(track, 1);
	const open = hooks.appendNext(track);
	open.writeFrame({ payload: new TextEncoder().encode("1.0"), timestamp: Timestamp.fromMillis(Number(open.start)) });
	const { client } = await runSubscribe(
		fx,
		new Subscribe({ requestId: 0n, trackNamespace: Path.from("test"), trackName: "video", subscriberPriority: 0 }),
	);
	try {
		const live = await nextUni(fx.uni);
		const reading = readGroup(live);
		const parameters = new Parameters();
		parameters.fillParameters = Filter.encodeFill(
			{ filter: { kind: "relative", groups: 1n }, groupOrder: "ascending", rangeFilters: false },
			fx.version,
		);
		await client.writer.u53(SubscribeUpdate.id);
		await new SubscribeUpdate({ requestId: 2n, parameters }).encode(client.writer, fx.version);
		expect(await client.reader.u53()).toBe(RequestOk.id);
		await RequestOk.decode(client.reader, fx.version);
		const fill = await nextUni(fx.uni);
		expect((await readFill(fill, "ascending")).objects).toEqual([{ group: 1, id: 0, payload: "1.0" }]);
		open.writeFrame({
			payload: new TextEncoder().encode("1.1"),
			timestamp: Timestamp.fromMillis(Number(open.start)),
		});
		open.finish();
		expect((await reading).objects).toEqual([
			{ id: 0, payload: "1.0" },
			{ id: 1, payload: "1.1" },
		]);
		// The live join's floor stays at group 1, so group 0 is never offered.
		expect(await opens(fx.uni.read(), clock)).toBe(false);
	} finally {
		open.finish();
		client.close();
		track.finish();
		track.close();
		fx.close();
	}
});

test.each([
	[4n, 0n],
	[1n, 1n],
])("draft-22: widening with a fill resumes a group a narrowing to %p.%p gave up", async (group, object) => {
	const fx = fixture();
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	writeGroup(track, 1);
	const open = hooks.appendNext(track);
	open.writeFrame({ payload: new TextEncoder().encode("1.0"), timestamp: Timestamp.fromMillis(Number(open.start)) });
	const { client } = await runSubscribe(
		fx,
		new Subscribe({ requestId: 0n, trackNamespace: Path.from("test"), trackName: "video", subscriberPriority: 0 }),
	);
	try {
		const live = await nextUni(fx.uni);
		const reading = readGroup(live).then(() => undefined, error);
		for (const [requestId, startGroup, startObject] of [
			[2n, group, object],
			[4n, 1n, 0n],
		] as const) {
			const parameters = new Parameters();
			parameters.subscriptionFilter = { kind: "absolute", startGroup, startObject };
			if (requestId === 4n)
				parameters.fillParameters = Filter.encodeFill(
					{ filter: { kind: "relative", groups: 1n }, groupOrder: "ascending", rangeFilters: false },
					fx.version,
				);
			await client.writer.u53(SubscribeUpdate.id);
			await new SubscribeUpdate({ requestId, parameters }).encode(client.writer, fx.version);
			expect(await client.reader.u53()).toBe(RequestOk.id);
			await RequestOk.decode(client.reader, fx.version);
		}
		expect(await reading).toMatchObject({ code: StreamCode.Cancel });
		open.writeFrame({
			payload: new TextEncoder().encode("1.1"),
			timestamp: Timestamp.fromMillis(Number(open.start) + 1),
		});
		open.finish();
		expect((await readServed(fx.uni, 2)).sort()).toEqual(["1.0", "1.1"]);
	} finally {
		open.finish();
		client.close();
		track.finish();
		track.close();
		fx.close();
	}
});

/** The payloads of the next `count` streams, each a fill or a group in whatever order they open. */
async function readServed(
	uni: ReadableStreamDefaultReader<ReadableStream<Uint8Array>>,
	count: number,
): Promise<string[]> {
	const served: string[] = [];
	for (let i = 0; i < count; i++) {
		const stream = await nextUni(uni);
		const reader = new Reader(stream, undefined, V22);
		if ((await reader.peekU62()) === BigInt(FetchHeader.type))
			served.push(...(await readFill(reader, "ascending")).objects.map(({ payload }) => payload));
		else served.push(...(await readGroup(reader)).objects.map(({ payload }) => payload));
	}
	return served;
}

test("a SUBSCRIBE carries no budget, so the publisher's own policy bounds it", async () => {
	const fx = fixture(Version.DRAFT_18);
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	const { client } = await runSubscribe(
		fx,
		new Subscribe({
			requestId: 0n,
			trackNamespace: Path.from("test"),
			trackName: "video",
			subscriberPriority: 128,
		}),
	);
	try {
		// With no group yet it asks history from time zero, whose groups only the publisher's max
		// age expires.
		const unbounded = [{ start: 0n, priority: -1 }];
		expect(track.subscription.peek()?.ranges).toEqual(unbounded);
		await client.writer.u53(SubscribeUpdate.id);
		await new SubscribeUpdate({ requestId: 2n }).encode(client.writer, fx.version);
		expect(await client.reader.u53()).toBe(RequestOk.id);
		await RequestOk.decode(client.reader, fx.version);
		expect(track.subscription.peek()?.ranges).toEqual(unbounded);
	} finally {
		client.close();
		track.finish();
		track.close();
		fx.close();
	}
});

for (const endObject of [BigInt(Number.MAX_SAFE_INTEGER), (1n << 60n) + 1n]) {
	test(`an IETF filter ending at object ${endObject} serves bounded model frames`, async () => {
		using _clock = manual();
		const fx = fixture();
		const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
		const { client } = await runSubscribe(
			fx,
			new Subscribe({
				requestId: 7n,
				trackNamespace: Path.from("test"),
				trackName: "video",
				subscriberPriority: 0,
				filter: { kind: "absolute", startGroup: 0n, startObject: 0n, endGroup: 0n, endObject },
			}),
		);
		try {
			writeGroup(track, 2);
			const stream = await nextUni(fx.uni);
			expect((await readGroup(stream)).objects).toEqual([
				{ id: 0, payload: "0.0" },
				{ id: 1, payload: "0.1" },
			]);
		} finally {
			fx.close();
			client.close();
		}
	});
}

test("a max age is never sent as MAX_CACHE_DURATION", () => {
	const properties = trackProperties(
		{
			compression: "none",
			timescale: null,
			maxAge: Duration.millis(7000),
			priority: 0,
			refresh: { ratio: null, interval: null },
		},
		true,
	);
	expect(properties.maxCacheDuration).toBeUndefined();
});

test.each(EVERY_DRAFT)(
	"%s: TRACK_STATUS reports sparse objectLargest whether or not properties are wanted",
	async (_alpn, version) => {
		for (const propertiesWanted of [true, false]) {
			const pair = createMockTransportPair(ALPNS[version]);
			const session = new NativeSession(pair.server, version, true);
			const { pub, origin } = publisher(pair.server, { session });
			const broadcast = publish(origin, Path.from("room"));
			const track = defined(broadcast.createTrack("video", { timescale: Timescale.MILLI }));
			const group = hooks.createEmpty(track, 1000n);
			group.writeFrame({ payload: new Uint8Array([1]), timestamp: Timestamp.fromMillis(1000) });
			group.writeFrame({ payload: new Uint8Array([2]), timestamp: Timestamp.fromMillis(1033) });

			const { stream, wire } = requestStream(version);
			await pub.runTrackStatusRequest(trackStatus("room", propertiesWanted), stream);
			const r = wire();
			expect(await r.u53()).toBe(TrackStatusOk.id);
			const ok = await TrackStatusOk.decode(r, version);
			expect(ok.largest).toEqual({ groupId: 1000n, objectId: 33n });
			origin.close();
		}
	},
);

test.each(EVERY_DRAFT)(
	"%s: bounded filter does not emit END_OF_TRACK from an excluded or truncated group",
	async (_alpn, version) => {
		const fx = fixture(version);
		const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
		const { client } = await runSubscribe(
			fx,
			new Subscribe({
				requestId: 7n,
				trackNamespace: Path.from("test"),
				trackName: "video",
				subscriberPriority: 0,
				filter: { kind: "absolute", startGroup: 1000n, startObject: 0n, endGroup: 1000n, endObject: 10n },
			}),
		);
		try {
			const group = hooks.createEmpty(track, 1000n);
			group.writeFrame({ payload: new TextEncoder().encode("f0"), timestamp: Timestamp.fromMillis(1000) });
			group.writeFrame({ payload: new TextEncoder().encode("f1"), timestamp: Timestamp.fromMillis(1033) });
			group.finish();
			track.finish();

			const stream = await nextUni(fx.uni);
			const reader = new Reader(stream, undefined, version);
			const header = await GroupMessage.decode(reader, version);
			expect(header.groupId).toBe(1000n);
			const idDelta = await reader.u53();
			expect(idDelta).toBe(0);
			expect(await reader.u53()).toBe(0); // extensions len
			expect(new TextDecoder().decode(await reader.read(await reader.u53()))).toBe("f0");
			// Capped at endObject=10: stream closes right after f0 with no END_OF_TRACK status.
			expect(await reader.done()).toBe(true);
		} finally {
			fx.close();
			client.close();
		}
	},
);

// Each Object ID is its frame's timestamp offset from the group start, computed in order from frame
// 0: a tie takes one past the previous ID and says how far past in TIMESTAMP_TIE. Mirrors the Rust
// `TimedIds`.
test.each(EVERY_DRAFT)(
	"%s: a group stream numbers tied frames past each other with TIMESTAMP_TIE",
	async (_alpn, version) => {
		const fx = fixture(version);
		const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
		const { client } = await runSubscribe(
			fx,
			new Subscribe({
				requestId: 7n,
				trackNamespace: Path.from("test"),
				trackName: "video",
				subscriberPriority: 0,
			}),
		);
		try {
			const group = hooks.createEmpty(track, 1000n);
			for (const [ms, payload] of [
				[1000, "f0"],
				[1033, "f1"],
				[1033, "f2"],
				[1100, "f3"],
			] as const)
				group.writeFrame({ payload: new TextEncoder().encode(payload), timestamp: Timestamp.fromMillis(ms) });
			group.finishAt(1133n);

			const reader = new Reader(await nextUni(fx.uni), undefined, version);
			expect((await GroupMessage.decode(reader, version)).groupId).toBe(1000n);
			const objects: { id: number; tie?: bigint; payload: string }[] = [];
			let id = -1;
			for (let i = 0; i < 4; i++) {
				id += (await reader.u53()) + 1;
				const properties = await reader.read(await reader.u53());
				const { tie } = new Cursor(properties, version).exact(properties.byteLength, decodeObjectProperties);
				const payload = new TextDecoder().decode(await reader.read(await reader.u53()));
				objects.push(tie === undefined ? { id, payload } : { id, tie, payload });
			}
			expect(objects).toEqual([
				{ id: 0, payload: "f0" },
				{ id: 33, payload: "f1" },
				{ id: 34, tie: 1n, payload: "f2" },
				{ id: 100, payload: "f3" },
			]);
			// Read the normal empty object without interpreting its properties as a media frame.
			expect(await reader.u53()).toBe(32);
			const block = new Cursor(await reader.read(await reader.u53()), version);
			expect([block.u62(), block.u62(), block.remaining]).toEqual([0x40b74n, 0n, 0]);
			expect([await reader.u53(), await reader.u53()]).toEqual([0, 0]);
		} finally {
			fx.close();
			client.close();
		}
	},
);

test("a tied GROUP_FIN above the safe integer limit still ends the stream", async () => {
	const version = Version.DRAFT_23;
	const fx = fixture(version);
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	const { client } = await runSubscribe(
		fx,
		new Subscribe({ requestId: 7n, trackNamespace: Path.from("test"), trackName: "video", subscriberPriority: 0 }),
	);
	try {
		const group = hooks.createEmpty(track, 0n);
		for (const ms of [0, Number.MAX_SAFE_INTEGER])
			group.writeFrame({ payload: new Uint8Array([1]), timestamp: Timestamp.fromMillis(ms) });
		group.finishAt(BigInt(Number.MAX_SAFE_INTEGER));
		const reader = new Reader(await nextUni(fx.uni), undefined, version);
		const header = await GroupMessage.decode(reader, version);
		const read = () => reader.decode((c) => Frame.decode(c, header.flags, false, true));
		await read();
		await read();
		expect(await read()).toMatchObject({ groupFin: true, tie: 1n });
		expect(await read()).toMatchObject({ idDelta: 0, payload: undefined });
	} finally {
		fx.close();
		client.close();
	}
});

// A copy that never held frame 0 can't prove the Object IDs its frames take, so it serves none
// rather than guessing. Mirrors the Rust `TimedIds::at` refusing with Unsupported.
test.each(EVERY_DRAFT)("%s: a group without its first frame is not served", async (_alpn, version) => {
	const fx = fixture(version);
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
	const { client } = await runSubscribe(
		fx,
		new Subscribe({ requestId: 7n, trackNamespace: Path.from("test"), trackName: "video", subscriberPriority: 0 }),
	);
	try {
		const group = hooks.receiveGroup(track, { start: 1000n, offset: 2 });
		group.writeFrame({ payload: new TextEncoder().encode("f2"), timestamp: Timestamp.fromMillis(1066) });
		group.finishAt(1100n);
		expect(hooks.groupLastTimedId(group, Timescale.MILLI)).toBe(100n);

		const reader = new Reader(await nextUni(fx.uni), undefined, version);
		expect((await GroupMessage.decode(reader, version)).groupId).toBe(1000n);
		await expect(reader.done()).rejects.toMatchObject({ code: StreamCode.Internal });
	} finally {
		fx.close();
		client.close();
	}
});

/**
 * A timed stream starting past Object 0 still starts at the first object when its ID reaches the start,
 * including an empty group whose only object is GROUP_FIN.
 */
test.each(
	EVERY_DRAFT.flatMap(([alpn, version]) =>
		(["early", "late", "empty"] as const).map((mode) => [alpn, version, mode] as const),
	),
)(
	"%s: a timed filter past Object 0 that reaches the first object sets FIRST_OBJECT (%s)",
	async (_alpn, version, mode) => {
		const late = mode === "late";
		const fx = fixture(version);
		const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
		const group = hooks.createEmpty(track, 1000n);
		// Frame 0 presents 30 ms past its group's start: Object ID 30.
		const write = () => {
			if (mode === "empty") {
				group.finishAt(1030n);
				return;
			}
			group.writeFrame({ payload: new TextEncoder().encode("f0"), timestamp: Timestamp.fromMillis(1030) });
			group.finish();
		};
		if (!late) write();
		const { client } = await runSubscribe(
			fx,
			new Subscribe({
				requestId: 7n,
				trackNamespace: Path.from("test"),
				trackName: "video",
				subscriberPriority: 0,
				groupOrder: "ascending",
				filter: { kind: "absolute", startGroup: 1000n, startObject: 30n, endGroup: 1001n, endObject: 0n },
			}),
		);
		try {
			const stream = nextUni(fx.uni);
			if (late) write();
			const reader = new Reader(await stream, undefined, version);
			const header = await GroupMessage.decode(reader, version);
			expect(header.groupId).toBe(1000n);
			expect(header.flags.firstObject).toBe(true);
			expect(await reader.u53()).toBe(30);
		} finally {
			fx.close();
			client.close();
		}
	},
);

test.each(EVERY_DRAFT)(
	"%s: standalone END_OF_TRACK translates final frame ordinal to sparse wire Object ID",
	async (_alpn, version) => {
		const fx = fixture(version);
		const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: null }));
		const { client } = await runSubscribe(
			fx,
			new Subscribe({
				requestId: 7n,
				trackNamespace: Path.from("test"),
				trackName: "video",
				subscriberPriority: 0,
			}),
		);
		try {
			const group = hooks.createEmpty(track, 1000n);
			group.writeFrame({ payload: new TextEncoder().encode("f0"), timestamp: Timestamp.fromMillis(1000) });
			group.writeFrame({ payload: new TextEncoder().encode("f1"), timestamp: Timestamp.fromMillis(1033) });
			group.finish();
			// Drain the group stream before finishing the track so END_OF_TRACK goes standalone.
			const groupStream = await nextUni(fx.uni);
			await readGroup(groupStream);

			track.finishAt({ group: 1000n, frame: 2 });
			const endStream = await nextUni(fx.uni);
			const reader = new Reader(endStream, undefined, version);
			const header = await GroupMessage.decode(reader, version);
			expect(header.groupId).toBe(1000n);
			// Frame 0 -> oid 0, frame 1 -> oid 33 => END_OF_TRACK at wire Object ID 34 (not ordinal 2).
			expect(await reader.u53()).toBe(34);
			expect(await reader.u53()).toBe(0);
			expect(await reader.u53()).toBe(0x04);
			expect(await reader.done()).toBe(true);
		} finally {
			fx.close();
			client.close();
		}
	},
);

function fetchRequest(fx: ReturnType<typeof fixture>, type: FetchType) {
	const request = requestStream(fx.version);
	const task = fx.pub.runFetch(new Fetch({ requestId: 2n, type }), request.stream);
	return { ...request, task };
}

const joinHead = { kind: "relativeJoining", subscription: 0n, offset: 0n } as const;
const nextObject = () =>
	new Subscribe({
		requestId: 0n,
		trackNamespace: Path.from("test"),
		trackName: "video",
		subscriberPriority: 0,
		filter: { kind: "nextObject" },
	});

test.each(["complete", "short"] as const)(
	"draft-18: a joining FETCH waits for the saved boundary (%s)",
	async (outcome) => {
		using clock = manual();
		const fx = fixture(Version.DRAFT_18);
		const track = defined(fx.broadcast.createTrack("video"));
		const group = hooks.createEmpty(track, 3n);
		const write = (value: number) =>
			group.writeFrame({ payload: Uint8Array.of(value), timestamp: Timestamp.unscaled(3n) });
		write(0);
		hooks.reportedLargest(track, { group: 3n, frame: 1 }, false);
		const request = fetchRequest(fx, joinHead);
		const { client, ok } = await runSubscribe(fx, nextObject());
		try {
			expect(ok.largest).toEqual({ groupId: 3n, objectId: 1n });
			expect(await settlesWithin(request.task, clock)).toBeFalse();
			expect(request.written).toEqual([]);
			if (outcome === "short") group.finish();
			else write(1);
			await request.task;
			const wire = request.wire();
			if (outcome === "short") expect(await refusalCode(wire, fx.version)).toBe(0x10);
			else {
				expect(await wire.u53()).toBe(FetchOk.id);
				expect((await FetchOk.decode(wire, fx.version)).endLocation).toEqual({ group: 3n, object: 2n });
			}
		} finally {
			client.close();
			fx.close();
		}
	},
);

test("draft-18: joining ranges cannot cross the subscription's starting group", async () => {
	const fx = fixture(Version.DRAFT_18);
	const track = defined(fx.broadcast.createTrack("video"));
	const group = hooks.createEmpty(track, 3n);
	group.writeFrame({ payload: Uint8Array.of(1), timestamp: Timestamp.unscaled(3n) });
	const { client } = await runSubscribe(fx, nextObject());
	try {
		for (const [type, code] of [
			[{ ...joinHead, offset: 1n }, 0x3],
			[{ kind: "absoluteJoining", subscription: 0n, group: 2n }, 0x3],
			[{ kind: "absoluteJoining", subscription: 0n, group: 4n }, 0x11],
		] as const) {
			const request = fetchRequest(fx, type);
			await request.task;
			expect(await refusalCode(request.wire(), fx.version)).toBe(code);
		}
		const request = fetchRequest(fx, { kind: "absoluteJoining", subscription: 0n, group: 3n });
		await request.task;
		expect(await request.wire().u53()).toBe(FetchOk.id);
	} finally {
		client.close();
		fx.close();
	}
});

test("draft-18: a paused join is empty until resumed, and empty again on pause", async () => {
	const fx = fixture(Version.DRAFT_18);
	const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI }));
	const { client } = await runSubscribe(fx, nextObject());
	const refused = async () => {
		const request = fetchRequest(fx, joinHead);
		await request.task;
		expect(await refusalCode(request.wire(), fx.version)).toBe(0x11);
	};
	try {
		await refused();
		writeGroup(track, 1);
		for (const [requestId, forward] of [
			[4n, false],
			[6n, true],
			[8n, false],
		] as const) {
			const parameters = new Parameters();
			parameters.forward = forward;
			await client.writer.u53(SubscribeUpdate.id);
			await new SubscribeUpdate({ requestId, parameters }).encode(client.writer, fx.version);
			expect(await client.reader.u53()).toBe(RequestOk.id);
			await RequestOk.decode(client.reader, fx.version);
			if (!forward) await refused();
			else {
				const request = fetchRequest(fx, joinHead);
				await request.task;
				expect(await request.wire().u53()).toBe(FetchOk.id);
			}
		}
	} finally {
		client.close();
		fx.close();
	}
});

test.each(["reset", "revoke"] as const)("FETCH withdraws unanswered history on %s", async (outcome) => {
	const grant = new Signal<Grant | undefined>(undefined);
	const fx = fixture(Version.DRAFT_18, grant);
	const track = defined(fx.broadcast.createTrack("video", { maxAge: null }));
	const group = hooks.createEmpty(track, 3n);
	group.writeFrame({ payload: Uint8Array.of(3), timestamp: Timestamp.unscaled(3n) });
	using requests = track.requests();
	const at = { group: 1n, object: 0n };
	const type = {
		kind: "standalone",
		trackNamespace: Path.from("test"),
		trackName: "video",
		start: at,
		end: at,
	} as const;
	const request = fetchRequest(fx, type);
	try {
		const fill = defined(await requests.requestedFill());
		expect(fill.isWanted(1n)).toBeTrue();
		if (outcome === "reset") request.cancel();
		else grant.set({ publish: new Path.Prefixes(), subscribe: new Path.Prefixes() });
		await request.task;
		await fill.unwanted(1n);
		if (outcome === "revoke") {
			expect(await refusalCode(request.wire(), fx.version)).toBe(0x1);
			const outside = fetchRequest(fx, type);
			await outside.task;
			expect(await refusalCode(outside.wire(), fx.version)).toBe(0x1);
		} else expect(request.written).toEqual([]);
		fill.close();
	} finally {
		fx.close();
	}
});

test("an empty live group cannot supply an implicit Largest or a whole group", async () => {
	const fx = fixture(Version.DRAFT_23);
	try {
		const track = defined(fx.broadcast.createTrack("video"));
		hooks.createEmpty(track, 0n);
		for (const filter of [
			{ kind: "relative", groups: 1n },
			{ kind: "absolute", startGroup: 0n, startObject: 0n, endGroup: 0n },
		] as const) {
			const request = fetchRequest(fx, {
				kind: "filtered",
				trackNamespace: Path.from("test"),
				trackName: "video",
				filter,
			});
			await request.task;
			expect(await refusalCode(request.wire(), fx.version)).toBe(0x3);
			expect(track.demand().wanted.peek()).toBeFalse();
		}
	} finally {
		fx.close();
	}
});

// With every byte acknowledged, only the FIN remains, so a stale group keeps waiting for clean EOF.
test.each([false, true])(
	"FETCH keeps judging publisher max age until the peer acknowledges FIN, resetting only unacknowledged bytes (bytes acked=%p)",
	async (acked) => {
		using clock = manual();
		const fx = fixture(Version.DRAFT_23);
		acknowledging(fx.pair.server);
		const asked = Promise.withResolvers<void>();
		const closing = Promise.withResolvers<void>();
		const ack = Promise.withResolvers<void>();
		const reset = new Once<true>();
		const stalled = new WritableStream<Uint8Array>({
			start(controller) {
				controller.signal.addEventListener("abort", () => reset.set(true));
			},
			close() {
				closing.resolve();
				return ack.promise;
			},
		});
		spyOn(fx.pair.server, "createUnidirectionalStream").mockImplementationOnce(async () =>
			withAcks(stalled, acked, asked),
		);
		const budget = Duration.millis(5000);
		const track = defined(fx.broadcast.createTrack("video", { timescale: Timescale.MILLI, maxAge: budget }));
		try {
			writeGroup(track, 1);
			const request = fetchRequest(fx, {
				kind: "filtered",
				trackNamespace: Path.from("test"),
				trackName: "video",
				filter: { kind: "relative", groups: 1n },
			});
			await closing.promise;
			await clock.advance(budget);
			expect(reset.peek()).toBeUndefined();
			writeGroup(track, 1);
			await clock.advance(budget.sub(Duration.millis(1)));
			expect(reset.peek()).toBeUndefined();
			await clock.advance(Duration.millis(1));
			if (acked) {
				if (!reset.peek()) await Promise.race([asked.promise, reset.changed()]);
				await yieldNow();
				expect(reset.peek()).toBeUndefined();
				ack.resolve();
			}
			await request.task;
			expect(track.demand().wanted.peek()).toBeFalse();
			expect(reset.peek()).toBe(acked ? undefined : true);
		} finally {
			ack.resolve();
			fx.close();
		}
	},
);

test("FETCH revocation resets a blocked response and releases its live reader", async () => {
	const grant = new Signal<Grant | undefined>(undefined);
	const fx = fixture(Version.DRAFT_23, grant);
	const parked = Promise.withResolvers<void>();
	const blocked = Promise.withResolvers<void>();
	const reset = new Once<true>();
	const stalled = new WritableStream<Uint8Array>({
		start(controller) {
			controller.signal.addEventListener("abort", () => reset.set(true));
		},
		write() {
			parked.resolve();
			return blocked.promise;
		},
	});
	spyOn(fx.pair.server, "createUnidirectionalStream").mockImplementationOnce(async () => stalled);
	const track = defined(fx.broadcast.createTrack("video"));
	const group = track.appendGroup({ timestamp: Timestamp.unscaled(0n), payload: Uint8Array.of(0) });
	try {
		const request = fetchRequest(fx, {
			kind: "filtered",
			trackNamespace: Path.from("test"),
			trackName: "video",
			filter: { kind: "relative", groups: 1n },
		});
		await parked.promise;
		expect(group.demand().wanted.peek()).toBeTrue();
		grant.set({ publish: new Path.Prefixes(), subscribe: new Path.Prefixes() });
		await request.task;
		expect(reset.peek()).toBeTrue();
		expect(group.demand().wanted.peek()).toBeFalse();
	} finally {
		blocked.resolve();
		fx.close();
	}
});

test("draft-18: a missing joining request expires without holding a subscription", async () => {
	using clock = manual();
	const fx = fixture(Version.DRAFT_18);
	try {
		const request = fetchRequest(fx, joinHead);
		await clock.advance(Duration.millis(10_000));
		await request.task;
		expect(await refusalCode(request.wire(), fx.version)).toBe(0x32);
	} finally {
		fx.close();
	}
});
