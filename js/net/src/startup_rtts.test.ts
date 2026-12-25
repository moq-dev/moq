/**
 * Exact startup round-trip tests mirroring `rs/moq-net/tests/integration/startup_rtts.rs`.
 *
 * A client asks for what it wants in its first flight: a lite-07 endpoint's first
 * ANNOUNCE_REQUEST and an IETF SUBSCRIBE go out without waiting on the server's SETUP
 * or the AUTH_OK to the connection's own credential. Joining a live stream directly or
 * through a warm relay takes an exact number of round trips.
 */

import { expect, test } from "bun:test";
import { Duration, now, sleep } from "@moq/clock";
import type { Manual } from "@moq/clock/test";
import type { Consumer as BroadcastConsumer } from "./broadcast.ts";
import { useManualClock } from "./clock.test-util.ts";
import { accept, connect, type Session } from "./connection/index.ts";
import { defined } from "./defined.test-util.ts";
import { ConnectTimeout, SessionCode, SessionError } from "./error.ts";
import { IetfSessionCode } from "./ietf/error.ts";
import * as Ietf from "./ietf/index.ts";
import { Setup } from "./ietf/setup.ts";
import { SetupOption, SetupOptions } from "./ietf/setup_options.ts";
import { decodeAnnounceBroadcastMaybe } from "./lite/announce.ts";
import * as Lite from "./lite/index.ts";
import { DataType } from "./lite/stream.ts";
import { createMockTransportPair, frameText, type MockTransport, textFrame, waitFor } from "./mock.ts";
import { Producer as OriginProducer } from "./origin.ts";
import * as Path from "./path.ts";
import { Reader, Writer } from "./stream.ts";
import { Timescale, Timestamp } from "./time.ts";
import type { Subscriber as TrackSubscriber } from "./track.ts";
import { withTimeout } from "./util/timeout.ts";
import { wireOf } from "./wire.ts";

const manual = useManualClock();

const TIMEOUT = Duration.secs(5);
const RTT = Duration.millis(100);
const HALF_RTT = Duration.millis(50);
const URL_TEST = new URL("https://localhost:4443/test");

/** Count ANNOUNCE_REQUEST messages written on lite-07 Announce Streams recorded by `recordUniWrites()`. */
async function countAnnounceRequests(writes: ReturnType<MockTransport["recordUniWrites"]>): Promise<number> {
	let count = 0;
	for (const stream of writes) {
		if (stream.first !== DataType.Announce) continue;
		const readable = new ReadableStream<Uint8Array>({
			start(controller) {
				for (const chunk of stream.chunks) controller.enqueue(chunk);
				controller.close();
			},
		});
		const reader = new Reader(readable, undefined, Lite.Version.DRAFT_07);
		const typ = await reader.u53();
		if (typ !== DataType.Announce) continue;
		for (;;) {
			const msg = await decodeAnnounceBroadcastMaybe(reader, Lite.Version.DRAFT_07);
			if (!msg) break;
			if (msg.status === "request") count++;
		}
	}
	return count;
}

/** Drive `work` on the manual clock, bounded by `TIMEOUT` of simulated time. */
function run<T>(clock: Manual, work: Promise<T>): Promise<T> {
	return clock.drive(withTimeout(work, TIMEOUT, "startup stalled"));
}

/** First frame of the first group `name` delivers on `broadcast`. */
async function firstFrame(
	broadcast: BroadcastConsumer,
	name: string,
): Promise<{ track: TrackSubscriber; text: string }> {
	const track = broadcast.track(name).subscribe();
	const group = await track.recvGroup();
	if (!group) throw new Error(`track ${name} ended before first group`);
	try {
		const frame = await group.readFrame();
		if (!frame) throw new Error(`group on ${name} ended before first frame`);
		return { track, text: frameText(frame) ?? "" };
	} finally {
		group.close();
	}
}

interface Startup {
	connected: number;
	discovered: number;
	catalog: number;
	media: number;
}

interface Viewer {
	startup: Startup;
	sessions: Session[];
	tracks: TrackSubscriber[];
	close(): void;
}

/**
 * Join `serverOrigin` the way a player does: ask for `"live"` before the session is up,
 * read its catalog, and only then subscribe to the media the catalog names.
 *
 * When `serverAcceptDelay` is set (e.g. `HALF_RTT`), the server starts accepting only once
 * the client's first flight reaches it, mirroring a Rust `moq-net` server whose `SetupAccept`
 * reads the client's SETUP before starting the session.
 */
async function join(
	clock: Manual,
	serverOrigin: OriginProducer,
	alpn: string,
	latency = HALF_RTT,
	serverAcceptDelay = Duration.ZERO,
): Promise<Viewer> {
	const origin = new OriginProducer();
	const pair = createMockTransportPair(alpn, { latency });
	const start = now();
	const elapsed = () => now().since(start).asMillis();

	const follow = origin.consume().follow(Path.from("live"));

	const connectClient = async () => {
		const client = await connect({ url: URL_TEST, transport: pair.client, consume: origin });
		await waitFor(client.auth.grant, (grant) => grant !== undefined);
		return { client, connected: elapsed() };
	};
	const acceptServer = async () => {
		if (!serverAcceptDelay.isZero()) await sleep(serverAcceptDelay);
		return accept({ transport: pair.server, url: URL_TEST, publish: serverOrigin.consume() });
	};
	const watch = async () => {
		const broadcast = defined(await waitFor(follow.active, (active) => active !== undefined));
		const discovered = elapsed();
		const cat = await firstFrame(broadcast, "catalog.json");
		expect(cat.text).toBe("video");
		const catalog = elapsed();
		const med = await firstFrame(broadcast, "video");
		expect(med.text).toBe("live key");
		const media = elapsed();
		return { discovered, catalog, media, tracks: [cat.track, med.track] };
	};

	const [{ client, connected }, server, { discovered, catalog, media, tracks }] = await run(
		clock,
		Promise.all([connectClient(), acceptServer(), watch()]),
	);

	return {
		startup: { connected, discovered, catalog, media },
		sessions: [client, server],
		tracks,
		close() {
			for (const t of tracks) t.close();
			follow.close();
			client.abort();
			server.abort();
			origin.close();
		},
	};
}

test("lite07 asks in the first flight", async () => {
	using clock = manual();
	const serverOrigin = new OriginProducer();
	const route = serverOrigin.route(Path.from("room"), { hidden: true });
	route.announce();

	const clientOrigin = new OriginProducer();
	// Mirrors Rust's `client_discovers_all = true`: ask before the session connects.
	const routes = clientOrigin.consume().routes();
	const follow = clientOrigin.consume().follow(Path.from("room"));

	const pair = createMockTransportPair(Lite.ALPN_07, { latency: HALF_RTT });
	const clientUnis = pair.client.recordUniWrites();

	const start = now();
	const sessions = Promise.all([
		connect({ url: URL_TEST, transport: pair.client, consume: clientOrigin }),
		accept({ transport: pair.server, url: URL_TEST, publish: serverOrigin.consume() }),
	]);

	// Advance to 3/4 RTT: before the server's SETUP or AUTH_OK can arrive at 1 RTT.
	const threeQuarters = Duration.millis((RTT.asMillis() * 3) / 4);
	await clock.advance(threeQuarters.saturatingSub(now().since(start)));
	expect(await countAnnounceRequests(clientUnis)).toBe(1);

	const [[client, server], broadcast] = await run(
		clock,
		Promise.all([sessions, waitFor(follow.active, (active) => active !== undefined)]),
	);
	expect(broadcast).toBeDefined();

	follow.close();
	routes.close();
	client.abort();
	server.abort();
	clientOrigin.close();
	serverOrigin.close();
});

test("ietf subscribe takes one round trip", async () => {
	// Preload the lazy IETF module so dynamic import doesn't distort Manual.drive().
	await import("./ietf/connection.ts");

	for (const alpn of [Ietf.ALPN.DRAFT_18, Ietf.ALPN.DRAFT_20, Ietf.ALPN.DRAFT_22, Ietf.ALPN.DRAFT_23]) {
		using clock = manual();
		const serverOrigin = new OriginProducer();
		const route = serverOrigin.route(Path.from("live/cam"), { hidden: true });
		route.broadcast.createTrack("video", { timescale: Timescale.MILLI });
		route.announce();

		const pair = createMockTransportPair(alpn, { latency: HALF_RTT });
		// Hold the server's uni streams (its SETUP) to prove SUBSCRIBE does not wait on it.
		pair.server.holdUnis();

		const start = now();
		const serverPromise = accept({ transport: pair.server, url: URL_TEST, publish: serverOrigin.consume() });

		const subscribeFlow = async () => {
			const client = await connect({ url: URL_TEST, transport: pair.client });
			const connectedMs = now().since(start).asMillis();
			// Before the server's SETUP arrives, auth acceptance is still pending.
			expect(wireOf(client).auth.accepted.peek()).toBe(false);
			const remote = defined(client.consumeBroadcast?.(Path.from("live/cam")));
			const track = remote.track("video").subscribe();
			await track.info();
			const elapsedMs = now().since(start).asMillis();
			return { client, track, connectedMs, elapsedMs };
		};

		const result = await run(clock, subscribeFlow());
		expect(result.connectedMs, `${alpn}: connect waited ${result.connectedMs}ms`).toBe(0);
		expect(result.elapsedMs, `${alpn}: subscribe took ${result.elapsedMs}ms`).toBe(RTT.asMillis());

		// Releasing the server's SETUP marks the client's credential accepted.
		pair.server.release();
		const [server] = await run(
			clock,
			Promise.all([serverPromise, waitFor(wireOf(result.client).auth.accepted, Boolean)]),
		);
		result.track.close();
		result.client.abort();
		server.abort();
		serverOrigin.close();
	}
});

test("ietf deferred client SETUP still rejects invalid server SETUP options", async () => {
	await import("./ietf/connection.ts");

	for (const [key, value, code] of [
		[SetupOption.Path, [0x2f], IetfSessionCode.InvalidPath],
		[SetupOption.Authority, [0x61], IetfSessionCode.InvalidAuthority],
	] as const) {
		using clock = manual();
		const pair = createMockTransportPair(Ietf.ALPN.DRAFT_22, { latency: HALF_RTT });
		const client = await run(clock, connect({ url: URL_TEST, transport: pair.client }));

		const setup = new Writer(await pair.server.createUnidirectionalStream(), Ietf.Version.DRAFT_22);
		await setup.u53(Setup.id);
		const parameters = new SetupOptions();
		parameters.setBytes(key, new Uint8Array(value));
		await new Setup({ parameters }).encode(setup, Ietf.Version.DRAFT_22);

		const closeInfo = await run(clock, pair.server.closed);
		expect(closeInfo.closeCode).toBe(code);
		expect(wireOf(client).auth.accepted.peek()).toBe(false);
		client.abort();
	}
});

test("ietf deferred client SETUP preserves peer close code on browser code-0 stream stop", async () => {
	await import("./ietf/connection.ts");
	using clock = manual();
	const pair = createMockTransportPair(Ietf.ALPN.DRAFT_22);
	const client = await connect({ url: URL_TEST, transport: pair.client });

	// Server accepts the client's SETUP uni stream, then cancels it with code 0 ahead of
	// closing the session with Unauthorized (mirroring Chrome's WT_SESSION_GONE ordering).
	const reader = pair.server.incomingUnidirectionalStreams.getReader();
	const next = await reader.read();
	reader.releaseLock();
	if (next.done) throw new Error("expected client SETUP uni stream");
	await next.value.cancel(Object.assign(new Error("gone"), { source: "stream", streamErrorCode: 0 }));

	// Peer CONNECTION_CLOSE arrives within SETUP_CLOSE_GRACE (10ms < 100ms).
	await clock.advance(Duration.millis(10));
	pair.server.close({ closeCode: SessionCode.Unauthorized, reason: "expired token" });

	const closed = await run(clock, Promise.resolve(client.closed));
	expect(closed).toBeInstanceOf(SessionError);
	expect((closed as SessionError).code).toBe(SessionCode.Unauthorized);
	expect(wireOf(client).auth.accepted.peek()).toBe(false);
});

test("ietf deferred client SETUP enforces connect timeout when server never sends SETUP", async () => {
	await import("./ietf/connection.ts");
	using clock = manual();
	const pair = createMockTransportPair(Ietf.ALPN.DRAFT_22);
	const client = await connect({
		url: URL_TEST,
		transport: pair.client,
		timeout: Duration.millis(500),
	});

	await clock.advance(Duration.millis(499));
	expect(client.closed.peek()).toBeUndefined();

	await clock.advance(Duration.millis(1));
	expect(client.closed.peek()).toBeInstanceOf(ConnectTimeout);
	expect((await pair.server.closed).closeCode).toBe(SessionCode.Timeout);
	expect(wireOf(client).auth.accepted.peek()).toBe(false);
});

test("lite07 warm join through a relay", async () => {
	using clock = manual();
	const HALF_UPLINK = Duration.millis(15);

	const publisher = new OriginProducer();
	const route = publisher.route(Path.from("live"), { hidden: true });
	const info = { timescale: Timescale.MILLI, maxAge: Duration.secs(30) };
	const catalog = route.broadcast.createTrack("catalog.json", info);
	if (!catalog) throw new Error("catalog track exists");
	const catGroup = catalog.appendGroup(textFrame("video"));
	catGroup.finish();

	const video = route.broadcast.createTrack("video", info);
	if (!video) throw new Error("video track exists");
	const past = video.appendGroup(textFrame("past key", Timestamp.fromMillis(1)));
	past.finish();
	const live = video.appendGroup(textFrame("live key", Timestamp.fromMillis(2)));
	route.announce();

	const uplinkOrigin = new OriginProducer();
	const uplinkFollow = uplinkOrigin.consume().follow(Path.from("live"));
	const uplinkPair = createMockTransportPair(Lite.ALPN_07, { latency: HALF_UPLINK });
	const [uplinkClient, uplinkServer] = await run(
		clock,
		Promise.all([
			connect({ url: URL_TEST, transport: uplinkPair.client, consume: uplinkOrigin }),
			accept({ transport: uplinkPair.server, url: URL_TEST, publish: publisher.consume() }),
		]),
	);
	const upstreamCopy = defined(
		await run(
			clock,
			waitFor(uplinkFollow.active, (active) => active !== undefined),
		),
	);
	const relay = new OriginProducer();
	const relayClaim = relay.claim(Path.from("live"));
	void (async () => {
		for await (const req of relayClaim.requested()) {
			req.serve(upstreamCopy.clone());
		}
	})();

	const first = await join(clock, relay, Lite.ALPN_07, HALF_RTT);
	await clock.advance(Duration.secs(1));

	// Warm join against an immediate JS server: 0 uplink RTTs, and 0.5 RTT faster discovery
	// than a server that waits for client SETUP before opening its own AUTH stream.
	const uplinkBidiImmediate = uplinkPair.client.recordBidiWrites();
	const warmJs = await join(clock, relay, Lite.ALPN_07, HALF_RTT);
	expect(uplinkBidiImmediate.length).toBe(0);
	expect(warmJs.startup).toEqual({
		connected: RTT.asMillis(),
		discovered: RTT.asMillis() + HALF_RTT.asMillis(),
		catalog: RTT.asMillis() * 2 + HALF_RTT.asMillis(),
		media: RTT.asMillis() * 3 + HALF_RTT.asMillis(),
	});

	// Warm join against a server accepting on the client's first flight (matching Rust's
	// SetupAccept timing in rs/moq-net/tests/integration/startup_rtts.rs): exact 1/2/3/4 RTTs
	// and 0 uplink RTTs.
	const uplinkBidiRustServer = uplinkPair.client.recordBidiWrites();
	const warmRustTiming = await join(clock, relay, Lite.ALPN_07, HALF_RTT, HALF_RTT);
	expect(uplinkBidiRustServer.length).toBe(0);
	expect(warmRustTiming.startup).toEqual({
		connected: RTT.asMillis(),
		discovered: RTT.asMillis() * 2,
		catalog: RTT.asMillis() * 3,
		media: RTT.asMillis() * 4,
	});

	warmRustTiming.close();
	warmJs.close();
	first.close();
	live.finish();
	relayClaim.close();
	uplinkFollow.close();
	uplinkClient.abort();
	uplinkServer.abort();
	relay.close();
	uplinkOrigin.close();
	publisher.close();
});

test("lite07 direct cold connect matches Rust startup RTTs", async () => {
	using clock = manual();
	const COLD_RTT = Duration.millis(200);
	const HALF_COLD_RTT = Duration.millis(100);

	// Mirrors #13597 cold-connect-200 in both directions:
	// server publishes agent.hang and client publishes caller.hang before dialing.
	const serverOrigin = new OriginProducer();
	const agentRoute = serverOrigin.route(Path.from("agent.hang"));
	const info = { timescale: Timescale.MILLI, maxAge: Duration.secs(30) };
	const agentCatalog = agentRoute.broadcast.createTrack("catalog.json", info);
	if (!agentCatalog) throw new Error("agent catalog track exists");
	agentCatalog.appendGroup(textFrame("audio")).finish();
	const agentAudio = agentRoute.broadcast.createTrack("audio", info);
	if (!agentAudio) throw new Error("agent audio track exists");
	const agentLive = agentAudio.appendGroup(textFrame("hello"));
	agentRoute.announce();

	const clientOrigin = new OriginProducer();
	const callerRoute = clientOrigin.route(Path.from("caller.hang"));
	const callerCatalog = callerRoute.broadcast.createTrack("catalog.json", info);
	if (!callerCatalog) throw new Error("caller catalog track exists");
	callerCatalog.appendGroup(textFrame("audio")).finish();
	const callerAudio = callerRoute.broadcast.createTrack("audio", info);
	if (!callerAudio) throw new Error("caller audio track exists");
	const callerLive = callerAudio.appendGroup(textFrame("hi"));
	callerRoute.announce();

	const pair = createMockTransportPair(Lite.ALPN_07, { latency: HALF_COLD_RTT });
	const start = now();
	const elapsed = () => now().since(start).asMillis();

	const followAgent = clientOrigin.consume().follow(Path.from("agent.hang"));
	const followCaller = serverOrigin.consume().follow(Path.from("caller.hang"));

	const connectClient = async () => {
		const client = await connect({
			url: URL_TEST,
			transport: pair.client,
			publish: clientOrigin.consume(),
			consume: clientOrigin,
		});
		await waitFor(client.auth.grant, (grant) => grant !== undefined);
		return { client, connected: elapsed() };
	};
	const acceptServer = () =>
		accept({
			transport: pair.server,
			url: URL_TEST,
			publish: serverOrigin.consume(),
			consume: serverOrigin,
		});

	const watchPath = async (follow: ReturnType<OriginProducer["follow"]>, expectedAudio: string) => {
		const broadcast = defined(await waitFor(follow.active, (active) => active !== undefined));
		const discovered = elapsed();
		const cat = await firstFrame(broadcast, "catalog.json");
		expect(cat.text).toBe("audio");
		const catalogMs = elapsed();
		const med = await firstFrame(broadcast, "audio");
		expect(med.text).toBe(expectedAudio);
		const mediaMs = elapsed();
		return { discovered, catalog: catalogMs, media: mediaMs, tracks: [cat.track, med.track] };
	};

	const [{ client, connected }, server, downlink, uplink] = await run(
		clock,
		Promise.all([connectClient(), acceptServer(), watchPath(followAgent, "hello"), watchPath(followCaller, "hi")]),
	);

	// Exact RTT counts over an established transport (excluding upstream QUIC/WebTransport
	// handshake, tracked separately in moq-dev/web-transport#706):
	// connected = 1 RTT, discovered = 1.5 RTT, catalog = 2.5 RTT, media = 3.5 RTT in both directions.
	expect(connected).toBe(COLD_RTT.asMillis());
	expect({ discovered: downlink.discovered, catalog: downlink.catalog, media: downlink.media }).toEqual({
		discovered: COLD_RTT.asMillis() + HALF_COLD_RTT.asMillis(),
		catalog: COLD_RTT.asMillis() * 2 + HALF_COLD_RTT.asMillis(),
		media: COLD_RTT.asMillis() * 3 + HALF_COLD_RTT.asMillis(),
	});
	expect({ discovered: uplink.discovered, catalog: uplink.catalog, media: uplink.media }).toEqual({
		discovered: COLD_RTT.asMillis() + HALF_COLD_RTT.asMillis(),
		catalog: COLD_RTT.asMillis() * 2 + HALF_COLD_RTT.asMillis(),
		media: COLD_RTT.asMillis() * 3 + HALF_COLD_RTT.asMillis(),
	});

	for (const t of [...downlink.tracks, ...uplink.tracks]) t.close();
	followAgent.close();
	followCaller.close();
	agentLive.finish();
	callerLive.finish();
	client.abort();
	server.abort();
	clientOrigin.close();
	serverOrigin.close();
});

test("lite07 a join retuned before the first group starts on its answer", async () => {
	using clock = manual();
	const publisher = new OriginProducer();
	const route = publisher.route(Path.from("live"), { hidden: true });
	const info = { timescale: Timescale.MILLI, maxAge: Duration.secs(30) };
	const audio = route.broadcast.createTrack("audio", info);
	if (!audio) throw new Error("audio track exists");
	route.announce();

	const viewer = new OriginProducer();
	const pair = createMockTransportPair(Lite.ALPN_07, { latency: HALF_RTT });
	const [client, server] = await run(
		clock,
		Promise.all([
			connect({ url: URL_TEST, transport: pair.client, consume: viewer }),
			accept({ transport: pair.server, url: URL_TEST, publish: publisher.consume() }),
		]),
	);

	const within = (millis: number) => ({
		ranges: [{ start: { live: { min: null, max: Duration.millis(millis) } } }],
	});

	const follow = viewer.consume().follow(Path.from("live"));
	const broadcast = defined(
		await run(
			clock,
			waitFor(follow.active, (active) => active !== undefined),
		),
	);
	const reader = broadcast.track("audio").subscribe(within(10_000));
	await run(clock, reader.info());

	await clock.advance(Duration.millis(RTT.asMillis() * 2));
	reader.update(within(10_140));
	await clock.advance(Duration.millis(RTT.asMillis() * 10));

	const published = now();
	const live = audio.appendGroup(textFrame("first"));

	const frame = await run(
		clock,
		(async () => {
			const group = await reader.recvGroup();
			if (!group) throw new Error("expected live group");
			try {
				return await group.readFrame();
			} finally {
				group.close();
			}
		})(),
	);
	expect(frameText(frame)).toBe("first");
	expect(now().since(published).asMillis()).toBe(HALF_RTT.asMillis());

	reader.close();
	follow.close();
	live.finish();
	client.abort();
	server.abort();
	viewer.close();
	publisher.close();
});
